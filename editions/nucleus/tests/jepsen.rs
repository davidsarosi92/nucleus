// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Jepsen-style tests on real processes (PLAN.md §M23 B5): five `nucleus
//! server` processes on 127.0.0.1, nodes of one cluster (three voters a
//! range, timestamps from the oracle or hybrid clocks), each serving SQL on the ranges —
//! and every node's way in through a proxy of the test's, so its traffic
//! can be cut and delayed.  Clients work all along while a nemesis, at
//! random, one fault at a time:
//!
//! - kills a node (`SIGKILL`) and starts it again;
//! - pauses one (`SIGSTOP`, then `SIGCONT`) — a process that stops and
//!   comes back with its clock jumped;
//! - cuts every way into one (its messages go out, nothing comes in: a
//!   one-way partition, as Jepsen's);
//! - delays every way into one.
//!
//! Two workloads, checked as Jepsen checks them:
//!
//! - **bank**: transfers between accounts, and reads of the total — which
//!   never changes, through any server, at any time; half the clients
//!   send a transfer as one string, half a statement at a time (as a
//!   driver does: longer between its read and its commit, gh #90);
//! - **list-append** (Elle's): transactions of appends to and reads of
//!   lists, their history kept in Elle's format; the checks here need no
//!   Java (each list's reads prefixes of one another, every element read
//!   appended by a transaction that may have committed, none twice, every
//!   committed append in the end), and with `ELLE_JAR` (elle-cli's jar;
//!   `ELLE_JAVA` a Java 21) Elle checks it for strict serializability —
//!   in real time's order, which the oracle's timestamps promise — or,
//!   with hybrid clocks, for serializability.
//!
//! `NUCLEUS_JEPSEN_TIMESTAMPS` is `oracle` or `hlc` (else the seed says);
//! `NUCLEUS_JEPSEN_SECS` sets how long the faults go on (20 s by default,
//! for CI; hours locally); `NUCLEUS_JEPSEN_SEED` repeats a run's choices;
//! `ELLE_OUT` keeps the history.  Unix only (signals).
#![cfg(unix)]

mod ports;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_client::Value;

const NODES: usize = 5;
const ACCOUNTS: i64 = 8;
const EACH: i64 = 1_000;
/// Lists a transaction may touch at once; each takes this many appends
/// before the next takes its place (Jepsen's `key-count`,
/// `max-writes-per-key`).
const ACTIVE: u64 = 6;
const APPENDS: u64 = 24;

/// When each operation succeeded, every workload's: the pauses a fault
/// causes are measured on it (§M23 B6).
static SUCCEEDED: Mutex<Vec<Instant>> = Mutex::new(Vec::new());

fn succeeded() {
    SUCCEEDED.lock().unwrap().push(Instant::now());
}

/// Statements that met another row count than their rows': every list
/// and register is made before the run, so a lookup of one finds its row
/// and an update of it changes one (an anomaly of its own — a statement
/// answered as if its row were not there, gh #47).
static WRONG_COUNTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn wrong_count(what: String) {
    eprintln!("wrong row count: {what}");
    WRONG_COUNTS.lock().unwrap().push(what);
}

/// A fault the nemesis did: what, to which node, when it began and when
/// it was healed.
struct Fault {
    what: &'static str,
    node: usize,
    began: Instant,
    healed: Instant,
}

/// A small generator of the test's own (SplitMix64), for its choices.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A TCP proxy to `target` that can be cut (every connection closed, new
/// ones refused) and delayed.
struct Proxy {
    addr: SocketAddr,
    cut: Arc<AtomicBool>,
    live: Arc<Mutex<Vec<TcpStream>>>,
    /// How late each chunk passes, in ms.
    delay: Arc<AtomicU64>,
}

impl Proxy {
    fn new(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let live: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let delay = Arc::new(AtomicU64::new(0));
        let (c, l, late) = (Arc::clone(&cut), Arc::clone(&live), Arc::clone(&delay));
        std::thread::spawn(move || {
            for inbound in listener.incoming() {
                let Ok(inbound) = inbound else { continue };
                if c.load(Ordering::Acquire) {
                    continue;
                }
                let Ok(outbound) = TcpStream::connect_timeout(&target, Duration::from_secs(1))
                else {
                    continue;
                };
                let mut keep = l.lock().unwrap();
                keep.push(inbound.try_clone().unwrap());
                keep.push(outbound.try_clone().unwrap());
                drop(keep);
                for (mut from, mut to) in [
                    (inbound.try_clone().unwrap(), outbound.try_clone().unwrap()),
                    (outbound, inbound),
                ] {
                    let late = Arc::clone(&late);
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 16 << 10];
                        while let Ok(n) = from.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                            let ms = late.load(Ordering::Acquire);
                            if ms > 0 {
                                std::thread::sleep(Duration::from_millis(ms));
                            }
                            if to.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                        let _ = from.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self {
            addr,
            cut,
            live,
            delay,
        }
    }

    fn set_cut(&self, cut: bool) {
        self.cut.store(cut, Ordering::Release);
        if cut {
            for s in self.live.lock().unwrap().drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    fn set_delay(&self, ms: u64) {
        self.delay.store(ms, Ordering::Release);
    }
}

struct Server {
    child: Option<Child>,
    args: Vec<String>,
    log: PathBuf,
}

impl Server {
    fn start(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&self.args)
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// `SIGSTOP` (`stop`) or `SIGCONT` to it.
    fn signal(&self, stop: bool) {
        if let Some(c) = &self.child {
            let sig = if stop { "-STOP" } else { "-CONT" };
            let _ = Command::new("kill")
                .args([sig, &c.id().to_string()])
                .status();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // (A paused process is killed as well.)
        self.kill();
    }
}

/// On a failure, the servers' logs' ends.
struct LogsOnFailure(PathBuf);

impl Drop for LogsOnFailure {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for i in 0..NODES {
            let log = std::fs::read_to_string(self.0.join(format!("n{i}.log"))).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(30).collect();
            eprintln!("---- n{i}.log, its last {} lines", tail.len());
            for line in tail.iter().rev() {
                eprintln!("{line}");
            }
        }
    }
}

fn connect(port: u16) -> Option<nucleus_client::Client> {
    try_connect(port).ok()
}

fn try_connect(port: u16) -> Result<nucleus_client::Client, nucleus_client::Error> {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        connect_timeout: Duration::from_secs(1),
        // (A paused server: given up, the next one tried.)
        read_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::Integer(n) => i64::from(*n),
        other => panic!("not an integer: {other:?}"),
    }
}

/// `sql` through the SQL port `port` until it succeeds, within `limit`.
fn until_ok(port: u16, sql: &str, limit: Duration) -> Vec<Vec<Value>> {
    let start = Instant::now();
    loop {
        let last = match try_connect(port) {
            Ok(mut c) => match c.rows(sql, &[]) {
                Ok(r) => return r,
                Err(e) => e.to_string(),
            },
            Err(e) => format!("no connection: {e}"),
        };
        assert!(
            start.elapsed() < limit,
            "{sql} at port {port}: not in {limit:?}: {last}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether an error says its transaction surely did not commit: a
/// conflict (`40001`), or the cluster's "not committed".  Any other — a
/// broken connection, an I/O error (`58030`), `40003` — leaves it
/// unknown.
fn definitely_not(e: &str) -> bool {
    e.contains("40001") || e.contains("not committed")
}

/// A client of the bank: transfers, and now and then the total read —
/// every total read that is not the whole is counted wrong.
fn banker(w: u64, ports: Vec<u16>, stop: Arc<AtomicBool>, wrong: Arc<Mutex<Vec<String>>>) -> u64 {
    let mut rng = Rng(0xBA4C ^ w);
    let mut at = w as usize % ports.len();
    let mut client = None;
    let mut done = 0;
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = client.as_mut() else {
            client = connect(ports[at]);
            if client.is_none() {
                at = (at + 1) % ports.len();
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        };
        let r = if rng.below(5) == 0 {
            c.rows("SELECT count(*), sum(balance) FROM accounts", &[])
                .map(|rows| {
                    let got = (int(&rows[0][0]), int(&rows[0][1]));
                    if got != (ACCOUNTS, ACCOUNTS * EACH) {
                        wrong
                            .lock()
                            .unwrap()
                            .push(format!("{got:?} through {}", ports[at]));
                    }
                })
        } else {
            let from = rng.below(ACCOUNTS as u64) as i64;
            let to = (from + 1 + rng.below(ACCOUNTS as u64 - 1) as i64) % ACCOUNTS;
            let amount = 1 + rng.below(10) as i64;
            let steps = [
                "BEGIN".to_string(),
                format!("UPDATE accounts SET balance = balance - {amount} WHERE id = {from}"),
                format!("UPDATE accounts SET balance = balance + {amount} WHERE id = {to}"),
                "COMMIT".to_string(),
            ];
            let sent = if w.is_multiple_of(2) {
                c.execute(&steps.join("; "), &[]).map(|_| ())
            } else {
                steps.iter().try_for_each(|s| c.execute(s, &[]).map(|_| ()))
            };
            sent.map(|()| done += 1)
        };
        if r.is_ok() {
            succeeded();
        }
        if let Err(e) = r {
            let s = e.to_string();
            let _ = c.execute("ROLLBACK", &[]);
            if !definitely_not(&s) {
                client = None;
                at = (at + 1) % ports.len();
            }
        }
    }
    done
}

/// A micro-operation: `Append(k, x)` or `Read(k, what was read)`.
#[derive(Clone, Debug)]
enum Mop {
    Append(u64, u64),
    Read(u64, Option<Vec<u64>>),
}

fn edn(mops: &[Mop]) -> String {
    let mut s = String::from("[");
    for (i, m) in mops.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        match m {
            Mop::Append(k, x) => write!(s, "[:append {k} {x}]").unwrap(),
            Mop::Read(k, None) => write!(s, "[:r {k} nil]").unwrap(),
            Mop::Read(k, Some(l)) => {
                let l: Vec<String> = l.iter().map(u64::to_string).collect();
                write!(s, "[:r {k} [{}]]", l.join(" ")).unwrap()
            }
        }
    }
    s.push(']');
    s
}

/// The list-append history: each transaction's invocation and outcome,
/// in the order they happened (one lock orders them).
struct History {
    start: Instant,
    lines: Mutex<Vec<String>>,
    /// Completed transactions: their outcome (`Some(true)` committed,
    /// `Some(false)` not, `None` unknown) and micro-operations.
    done: Mutex<Vec<(Option<bool>, Vec<Mop>)>>,
    /// The next element to append, and appends planned so far.
    next: AtomicU64,
}

impl History {
    fn record(&self, ty: &str, process: u64, mops: &[Mop]) {
        let mut lines = self.lines.lock().unwrap();
        let index = lines.len();
        let time = self.start.elapsed().as_nanos();
        lines.push(format!(
            "{{:type :{ty}, :f :txn, :value {}, :process {process}, :time {time}, :index {index}}}",
            edn(mops)
        ));
    }
}

/// The lists a transaction planned at append count `n` may touch.
fn active(n: u64) -> std::ops::Range<u64> {
    let base = n / APPENDS;
    base..base + ACTIVE
}

/// A client of the lists: transactions of one to four micro-operations,
/// each recorded as Elle wants — `:ok` with what it read, `:fail` when it
/// surely did not commit, `:info` when that is not known (its process
/// then a new one, as Jepsen's).
fn lister(w: u64, ports: Vec<u16>, stop: Arc<AtomicBool>, h: Arc<History>) {
    let mut rng = Rng(0x1157 ^ w);
    let mut at = w as usize % ports.len();
    let mut process = w;
    let mut client = None;
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = client.as_mut() else {
            client = connect(ports[at]);
            if client.is_none() {
                at = (at + 1) % ports.len();
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        };
        let mut mops = Vec::new();
        for _ in 0..1 + rng.below(4) {
            let planned = h.next.load(Ordering::Relaxed);
            let keys = active(planned);
            let k = keys.start + rng.below(ACTIVE);
            if rng.below(2) == 0 {
                mops.push(Mop::Read(k, None));
            } else {
                let x = h.next.fetch_add(1, Ordering::Relaxed);
                mops.push(Mop::Append(k, x));
            }
        }
        h.record("invoke", process, &mops);
        let mut out = mops.clone();
        let port = ports[at];
        let run =
            |c: &mut nucleus_client::Client, out: &mut Vec<Mop>| -> Result<(), (bool, String)> {
                let sure = |e: nucleus_client::Error| {
                    let s = e.to_string();
                    (true, s)
                };
                c.execute("BEGIN", &[]).map_err(sure)?;
                for m in out.iter_mut() {
                    match m {
                        Mop::Append(k, x) => {
                            let r = c
                                .execute(
                                    &format!("UPDATE lists SET v = v || ' {x}' WHERE k = {k}"),
                                    &[],
                                )
                                .map_err(sure)?;
                            if r.count != 1 {
                                wrong_count(format!(
                                    "p{process} through {port}: list {k}'s append of {x} \
                                     updated {} rows",
                                    r.count
                                ));
                            }
                        }
                        Mop::Read(k, r) => {
                            let rows = c
                                .rows(&format!("SELECT v FROM lists WHERE k = {k}"), &[])
                                .map_err(sure)?;
                            if rows.len() != 1 {
                                wrong_count(format!(
                                    "p{process} through {port}: list {k} read as {} rows",
                                    rows.len()
                                ));
                            }
                            let l = match rows.first().and_then(|row| row.first()) {
                                Some(Value::Text(t)) => t
                                    .split_whitespace()
                                    .map(|x| x.parse::<u64>().expect("an element"))
                                    .collect(),
                                _ => Vec::new(),
                            };
                            *r = Some(l);
                        }
                    }
                }
                // The commit: an error here may or may not have committed it.
                let r = c
                    .execute("COMMIT", &[])
                    .map_err(|e| (false, e.to_string()))?;
                if r.command != "COMMIT" {
                    wrong_count(format!(
                        "p{process} through {port}: a commit answered {:?}",
                        r.command
                    ));
                }
                Ok(())
            };
        match run(c, &mut out) {
            Ok(()) => {
                succeeded();
                h.record("ok", process, &out);
                h.done.lock().unwrap().push((Some(true), out));
            }
            Err((before_commit, e)) => {
                let _ = c.execute("ROLLBACK", &[]);
                if before_commit || definitely_not(&e) {
                    h.record("fail", process, &mops);
                    h.done.lock().unwrap().push((Some(false), mops));
                } else {
                    h.record("info", process, &mops);
                    h.done.lock().unwrap().push((None, mops));
                    process += 1_000;
                }
                if !definitely_not(&e) {
                    client = None;
                    at = (at + 1) % ports.len();
                }
            }
        }
    }
}

/// The checks that need no Java: each list's reads prefixes of one
/// another, every element read appended to it by a transaction that may
/// have committed, none twice; every committed append in `last`, the
/// lists as read in the end.  The committed transactions.
fn self_check(h: &History, last: &HashMap<u64, Vec<u64>>) -> Result<usize, String> {
    let done = h.done.lock().unwrap();
    let mut may: HashMap<u64, u64> = HashMap::new(); // element → list
    let mut sure: Vec<(u64, u64)> = Vec::new();
    for (outcome, mops) in done.iter() {
        for m in mops {
            if let Mop::Append(k, x) = m
                && *outcome != Some(false)
            {
                may.insert(*x, *k);
                if *outcome == Some(true) {
                    sure.push((*k, *x));
                }
            }
        }
    }
    let mut longest: HashMap<u64, Vec<u64>> = last.clone();
    let reads = done
        .iter()
        .filter(|(o, _)| *o == Some(true))
        .flat_map(|(_, mops)| mops.iter())
        .filter_map(|m| match m {
            Mop::Read(k, Some(l)) => Some((*k, l.clone())),
            _ => None,
        })
        .chain(last.iter().map(|(k, l)| (*k, l.clone())));
    for (k, l) in reads {
        let mut seen = HashSet::new();
        for x in &l {
            if !seen.insert(*x) {
                return Err(format!("list {k} holds {x} twice: {l:?}"));
            }
            if may.get(x) != Some(&k) {
                return Err(format!("list {k}: {x} never appended to it"));
            }
        }
        let best = longest.entry(k).or_default();
        let (short, long) = if l.len() <= best.len() {
            (l.as_slice(), best.as_slice())
        } else {
            (best.as_slice(), l.as_slice())
        };
        if short != &long[..short.len()] {
            return Err(format!(
                "list {k}: reads not prefixes of one another: {short:?}, {long:?}"
            ));
        }
        if l.len() > best.len() {
            *best = l;
        }
    }
    for (k, x) in sure {
        if !last.get(&k).is_some_and(|l| l.contains(&x)) {
            return Err(format!("list {k}: {x} committed, then lost"));
        }
    }
    Ok(done.iter().filter(|(o, _)| *o == Some(true)).count())
}

/// Elle's verdict on the history at `path` (`None` without `ELLE_JAR`).
fn elle(path: &Path, model: &str) -> Option<(bool, String)> {
    let jar = std::env::var("ELLE_JAR").ok()?;
    let java = std::env::var("ELLE_JAVA").unwrap_or_else(|_| "java".into());
    let out = Command::new(java)
        .args(["-Xmx2g", "-jar", &jar, "--model", "list-append"])
        .args(["--consistency-models", model, "--output", "json"])
        .arg(path)
        .output()
        .expect("run elle-cli");
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    let valid = if report.contains("\"valid?\":true") {
        true
    } else if report.contains("\"valid?\":false") {
        false
    } else {
        panic!(
            "elle-cli: {}\n{report}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    Some((valid, report))
}

/// An operation on a register: a read (what it read), a write, a
/// compare-and-set (`old`, `new`).
#[derive(Clone, Copy, Debug)]
enum RegOp {
    Read(Option<i64>),
    Write(i64),
    Cas(i64, i64),
}

/// An event of the registers' history: its register, process, type
/// (`invoke`, `ok`, `fail`, `info`) and operation.
#[derive(Clone, Copy, Debug)]
struct RegEvent {
    key: u64,
    process: u64,
    ty: &'static str,
    op: RegOp,
    /// When it happened, since the test began (a failure's history).
    at: Duration,
}

/// Registers each take this many operations, then the next one takes
/// their place (Jepsen's independent keys: short histories keep
/// linearizability's check cheap).
const REG_OPS: u64 = 100;

struct Registers {
    began: Instant,
    events: Mutex<Vec<RegEvent>>,
    /// The errors operations failed with, by register and process (a
    /// failure's history).
    errors: Mutex<Vec<(u64, u64, String)>>,
    /// Operations planned, and the next value written (each written once).
    ops: AtomicU64,
    value: AtomicU64,
}

impl Registers {
    fn record(&self, key: u64, process: u64, ty: &'static str, op: RegOp) {
        self.events.lock().unwrap().push(RegEvent {
            key,
            process,
            ty,
            op,
            at: self.began.elapsed(),
        });
    }
}

/// A client of the registers: reads, writes and compare-and-sets, each
/// one statement of its own (no transaction around it).
fn registrar(w: u64, ports: Vec<u16>, stop: Arc<AtomicBool>, regs: Arc<Registers>) {
    let mut rng = Rng(0x4E6 ^ w);
    let mut at = w as usize % ports.len();
    let mut process = 100 + w;
    let mut client = None;
    let mut seen = 0i64;
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = client.as_mut() else {
            client = connect(ports[at]);
            if client.is_none() {
                at = (at + 1) % ports.len();
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        };
        let k = regs.ops.fetch_add(1, Ordering::Relaxed) / REG_OPS;
        let op = match rng.below(3) {
            0 => RegOp::Read(None),
            1 => RegOp::Write(regs.value.fetch_add(1, Ordering::Relaxed) as i64),
            _ => RegOp::Cas(seen, regs.value.fetch_add(1, Ordering::Relaxed) as i64),
        };
        regs.record(k, process, "invoke", op);
        let r = match op {
            RegOp::Read(_) => c
                .rows(&format!("SELECT v FROM regs WHERE k = {k}"), &[])
                .map(|rows| {
                    if rows.len() != 1 {
                        wrong_count(format!(
                            "p{process} through {}: register {k} read as {} rows",
                            ports[at],
                            rows.len()
                        ));
                        return None;
                    }
                    let v = int(&rows[0][0]);
                    seen = v;
                    Some(RegOp::Read(Some(v)))
                }),
            RegOp::Write(x) => c
                .execute(&format!("UPDATE regs SET v = {x} WHERE k = {k}"), &[])
                .map(|r| {
                    if r.count != 1 {
                        wrong_count(format!(
                            "p{process} through {}: register {k}'s write of {x} updated {} \
                             rows",
                            ports[at], r.count
                        ));
                    }
                    Some(op)
                }),
            RegOp::Cas(old, new) => c
                .execute(
                    &format!("UPDATE regs SET v = {new} WHERE k = {k} AND v = {old}"),
                    &[],
                )
                .map(|r| (r.count == 1).then_some(op)),
        };
        match r {
            Ok(Some(done)) => {
                succeeded();
                regs.record(k, process, "ok", done)
            }
            // A compare-and-set that found another value.
            Ok(None) => regs.record(k, process, "fail", op),
            Err(e) => {
                let e = e.to_string();
                regs.errors.lock().unwrap().push((k, process, e.clone()));
                // A read changes nothing: failed, whatever happened.
                if matches!(op, RegOp::Read(_)) || definitely_not(&e) {
                    regs.record(k, process, "fail", op);
                } else {
                    regs.record(k, process, "info", op);
                    process += 1_000;
                }
                if !definitely_not(&e) {
                    client = None;
                    at = (at + 1) % ports.len();
                }
            }
        }
    }
}

/// Whether one register's history is linearizable from the value `init`
/// (the raft crate's checker: Wing and Gong's search with Lowe's memo).
/// `ops`: each completed or unknown operation, its invocation's and
/// completion's places in the history (`None` for an unknown one: it may
/// take effect at any time after it began, or never).
fn linearizable(init: i64, ops: &[(usize, Option<usize>, RegOp)]) -> bool {
    use nucleus_raft::linearizable::{Operation, Register, RegisterOp, check};
    // (Values as the model's: every one the test writes is at least 0.)
    let v = |x: i64| u64::try_from(x).expect("a value of the test's");
    let history: Vec<Operation<RegisterOp, Option<u64>>> = ops
        .iter()
        .map(|&(call, ret, op)| {
            let (op, out) = match op {
                RegOp::Read(r) => (RegisterOp::Read, r.map(v)),
                RegOp::Write(x) => (RegisterOp::Write(v(x)), None),
                // A compare-and-set that took effect found its `old`.
                RegOp::Cas(old, new) => (RegisterOp::Cas(v(old), v(new)), Some(v(old))),
            };
            Operation {
                call: call as u64,
                ret: ret.map(|r| (r as u64, out)),
                op,
            }
        })
        .collect();
    check(&Register(Some(v(init))), &history).is_ok()
}

/// Each register's operations, in Knossos's terms: completed (`ok`) and
/// unknown (`info`) ones, at their places in the register's history
/// (failed ones did nothing and are left out).
fn per_register(events: &[RegEvent]) -> HashMap<u64, Vec<(usize, Option<usize>, RegOp)>> {
    let mut regs: HashMap<u64, Vec<(usize, Option<usize>, RegOp)>> = HashMap::new();
    let mut open: HashMap<(u64, u64), (usize, RegOp)> = HashMap::new();
    let mut place: HashMap<u64, usize> = HashMap::new();
    for ev in events {
        let at = place.entry(ev.key).or_default();
        *at += 1;
        let at = *at;
        match ev.ty {
            "invoke" => {
                open.insert((ev.key, ev.process), (at, ev.op));
            }
            ty => {
                let (call, op) = open.remove(&(ev.key, ev.process)).expect("an invocation");
                match ty {
                    "ok" => regs
                        .entry(ev.key)
                        .or_default()
                        .push((call, Some(at), ev.op)),
                    "info" => regs.entry(ev.key).or_default().push((call, None, op)),
                    _ => {}
                }
            }
        }
    }
    regs
}

/// One register's history in Knossos's form (the cas-register model), its
/// first write the value every register starts with.
fn knossos_edn(key: u64, events: &[RegEvent]) -> String {
    let mut out = String::from(
        "{:process 0, :type :invoke, :f :write, :value 0}\n{:process 0, :type :ok, :f :write, :value 0}\n",
    );
    for ev in events.iter().filter(|e| e.key == key) {
        let (f, value) = match (ev.op, ev.ty) {
            (RegOp::Read(None), _) => ("read", "nil".to_string()),
            (RegOp::Read(Some(v)), _) => ("read", v.to_string()),
            (RegOp::Write(x), _) => ("write", x.to_string()),
            (RegOp::Cas(old, new), _) => ("cas", format!("[{old} {new}]")),
        };
        writeln!(
            out,
            "{{:process {}, :type :{}, :f :{f}, :value {value}}}",
            ev.process, ev.ty
        )
        .unwrap();
    }
    out
}

/// Knossos's verdicts (elle-cli's cas-register model) on the histories in
/// `files`: those not linearizable (`None` without `ELLE_JAR`).
fn knossos(files: &[PathBuf]) -> Option<Vec<String>> {
    let jar = std::env::var("ELLE_JAR").ok()?;
    let java = std::env::var("ELLE_JAVA").unwrap_or_else(|_| "java".into());
    let mut bad = Vec::new();
    for chunk in files.chunks(100) {
        let out = Command::new(&java)
            .args(["-Xmx2g", "-jar", &jar, "--model", "cas-register"])
            .args(chunk)
            .output()
            .expect("run elle-cli");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut judged = 0;
        for line in text.lines() {
            let mut w = line.split_whitespace();
            if let (Some(f), Some(v), None) = (w.next(), w.next(), w.next())
                && f.ends_with(".edn")
            {
                judged += 1;
                if v != "true" {
                    bad.push(format!("{f} {v}"));
                }
            }
        }
        assert_eq!(
            judged,
            chunk.len(),
            "elle-cli: {}\n{text}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Some(bad)
}

/// The faults, one at a time until `stop`: each held a while, then
/// healed.  What it did, for the report.
fn nemesis(
    servers: Arc<Mutex<Vec<Server>>>,
    proxies: Arc<Vec<Proxy>>,
    stop: Arc<AtomicBool>,
    seed: u64,
) -> Vec<Fault> {
    let mut rng = Rng(seed);
    let mut log = Vec::new();
    let nap = |stop: &AtomicBool, d: Duration| {
        let end = Instant::now() + d;
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    while !stop.load(Ordering::Relaxed) {
        nap(&stop, Duration::from_millis(1_000 + rng.below(2_000)));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let n = rng.below(NODES as u64) as usize;
        let hold = Duration::from_millis(1_000 + rng.below(3_000));
        let began = Instant::now();
        let what = match rng.below(4) {
            0 => {
                servers.lock().unwrap()[n].kill();
                nap(&stop, hold);
                servers.lock().unwrap()[n].start();
                "killed, started again"
            }
            1 => {
                servers.lock().unwrap()[n].signal(true);
                // (Always resumed, even when stopping.)
                std::thread::sleep(hold);
                servers.lock().unwrap()[n].signal(false);
                "paused"
            }
            2 => {
                proxies[n].set_cut(true);
                nap(&stop, hold);
                proxies[n].set_cut(false);
                "cut off from what comes in"
            }
            _ => {
                let ms = 20 + rng.below(180);
                proxies[n].set_delay(ms);
                nap(&stop, hold);
                proxies[n].set_delay(0);
                "slow to reach"
            }
        };
        log.push(Fault {
            what,
            node: n,
            began,
            healed: Instant::now(),
        });
    }
    log
}

#[test]
fn a_cluster_through_a_nemesis() {
    let secs: u64 = std::env::var("NUCLEUS_JEPSEN_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let seed: u64 = std::env::var("NUCLEUS_JEPSEN_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        });
    let source = std::env::var("NUCLEUS_JEPSEN_TIMESTAMPS")
        .unwrap_or_else(|_| ["oracle", "hlc"][(seed % 2) as usize].into());
    // (Hybrid clocks promise real time's order of transactions on one key
    // alone.)
    let model = match source.as_str() {
        "oracle" => "strict-serializable",
        _ => "serializable",
    };
    eprintln!("NUCLEUS_JEPSEN_SEED={seed}, timestamps from {source}, {secs} s of faults");
    let root = std::env::temp_dir().join(format!("nucleus-jepsen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ports = ports::spare_ports(2 * NODES);
    let (node_ports, sql_ports) = (ports[..NODES].to_vec(), ports[NODES..].to_vec());
    let listen = |i: usize| format!("127.0.0.1:{}", node_ports[i]);
    // Every node's way in: through its proxy.
    let proxies: Arc<Vec<Proxy>> = Arc::new(
        (0..NODES)
            .map(|i| Proxy::new(listen(i).parse().unwrap()))
            .collect(),
    );
    let advertised = |i: usize| proxies[i].addr.to_string();
    let dir = |i: usize| root.join(format!("n{i}"));
    let init = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "cluster",
            "init",
            dir(0).to_str().unwrap(),
            "--address",
            &advertised(0),
            "--locality",
            "zone=a",
            "--timestamps",
            &source,
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let _logs = LogsOnFailure(root.clone());
    let servers: Vec<Server> = (0..NODES)
        .map(|i| {
            let mut args = vec![
                "server".to_string(),
                dir(i).to_str().unwrap().to_string(),
                "--listen".into(),
                listen(i),
                "--locality".into(),
                format!("zone={}", ["a", "b", "c", "d", "e"][i]),
                "--cluster-sql".into(),
                format!("127.0.0.1:{}", sql_ports[i]),
            ];
            if i > 0 {
                args.extend([
                    "--join".into(),
                    advertised(0),
                    "--advertise".into(),
                    advertised(i),
                ]);
            }
            let mut s = Server {
                child: None,
                args,
                log: root.join(format!("n{i}.log")),
            };
            s.start();
            s
        })
        .collect();
    let servers = Arc::new(Mutex::new(servers));
    let limit = Duration::from_secs(120);
    until_ok(
        sql_ports[0],
        "CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance INT NOT NULL)",
        limit,
    );
    let values: Vec<String> = (0..ACCOUNTS).map(|i| format!("({i}, {EACH})")).collect();
    until_ok(
        sql_ports[0],
        &format!("INSERT INTO accounts VALUES {}", values.join(", ")),
        limit,
    );
    until_ok(
        sql_ports[0],
        "CREATE TABLE IF NOT EXISTS lists (k INT PRIMARY KEY, v TEXT NOT NULL)",
        limit,
    );
    // Lists made at the start: more than a run appends to (checked at
    // the end).
    let lists = 300 + secs * 5;
    for chunk in (0..lists).collect::<Vec<_>>().chunks(500) {
        let values: Vec<String> = chunk.iter().map(|k| format!("({k}, '')")).collect();
        until_ok(
            sql_ports[0],
            &format!("INSERT INTO lists VALUES {}", values.join(", ")),
            limit,
        );
    }
    let registers = 100 + secs;
    until_ok(
        sql_ports[0],
        "CREATE TABLE IF NOT EXISTS regs (k INT PRIMARY KEY, v INT NOT NULL)",
        limit,
    );
    let values: Vec<String> = (0..registers).map(|k| format!("({k}, 0)")).collect();
    until_ok(
        sql_ports[0],
        &format!("INSERT INTO regs VALUES {}", values.join(", ")),
        limit,
    );
    // Every node in service before the faults begin.
    for &p in &sql_ports {
        until_ok(p, "SELECT count(*) FROM accounts", limit);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let wrong: Arc<Mutex<Vec<String>>> = Arc::default();
    let history = Arc::new(History {
        start: Instant::now(),
        lines: Mutex::new(Vec::new()),
        done: Mutex::new(Vec::new()),
        next: AtomicU64::new(1),
    });
    let bankers: Vec<_> = (0..4)
        .map(|w| {
            let (ports, stop, wrong) = (sql_ports.clone(), stop.clone(), wrong.clone());
            std::thread::spawn(move || banker(w, ports, stop, wrong))
        })
        .collect();
    let listers: Vec<_> = (0..5)
        .map(|w| {
            let (ports, stop, h) = (sql_ports.clone(), stop.clone(), history.clone());
            std::thread::spawn(move || lister(w, ports, stop, h))
        })
        .collect();
    let regs = Arc::new(Registers {
        began: Instant::now(),
        events: Mutex::new(Vec::new()),
        errors: Mutex::new(Vec::new()),
        ops: AtomicU64::new(0),
        value: AtomicU64::new(1),
    });
    let registrars: Vec<_> = (0..3)
        .map(|w| {
            let (ports, stop, regs) = (sql_ports.clone(), stop.clone(), regs.clone());
            std::thread::spawn(move || registrar(w, ports, stop, regs))
        })
        .collect();
    let calm = Arc::new(AtomicBool::new(false));
    let faults = {
        let (servers, proxies, calm) = (servers.clone(), proxies.clone(), calm.clone());
        std::thread::spawn(move || nemesis(servers, proxies, calm, seed))
    };
    std::thread::sleep(Duration::from_secs(secs));
    // Calm: every fault healed, then the clients a while longer.
    calm.store(true, Ordering::Relaxed);
    let log = faults.join().unwrap();
    for (i, p) in proxies.iter().enumerate() {
        p.set_cut(false);
        p.set_delay(0);
        let mut s = servers.lock().unwrap();
        s[i].signal(false);
        if s[i].child.is_none() {
            s[i].start();
        }
    }
    let commits = || {
        history
            .done
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| *o == Some(true))
            .count()
    };
    let ok_before = commits();
    // At least 5 s, and until ten more have committed — however slow the
    // machine (a debug build on a CI runner) — within a bound.
    std::thread::sleep(Duration::from_secs(5));
    let calm_until = Instant::now() + Duration::from_secs(120);
    while commits() < ok_before + 10 && Instant::now() < calm_until {
        std::thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::Relaxed);
    let run_end = Instant::now();
    let transfers: u64 = bankers.into_iter().map(|b| b.join().unwrap()).sum();
    for l in listers.into_iter().chain(registrars) {
        l.join().unwrap();
    }
    // Each fault's pause: the longest time no operation succeeded, from
    // when it began to 10 s past its healing (or the next fault).
    let oks = {
        let mut v = SUCCEEDED.lock().unwrap().clone();
        v.sort_unstable();
        v
    };
    let mut pauses: HashMap<&str, Vec<Duration>> = HashMap::new();
    for (i, f) in log.iter().enumerate() {
        let end = log
            .get(i + 1)
            .map_or(f.healed + Duration::from_secs(10), |n| n.began)
            .min(f.healed + Duration::from_secs(10))
            .min(run_end);
        let mut last = f.began;
        let mut longest = Duration::ZERO;
        for &t in oks.iter().filter(|&&t| t > f.began && t <= end) {
            longest = longest.max(t - last);
            last = t;
        }
        longest = longest.max(end.saturating_duration_since(last));
        eprintln!(
            "{:7.1}s n{} {} for {:?}: the longest pause {longest:?}",
            (f.began - history.start).as_secs_f64(),
            f.node,
            f.what,
            f.healed - f.began
        );
        pauses.entry(f.what).or_default().push(longest);
    }
    let mut kinds: Vec<_> = pauses.into_iter().collect();
    kinds.sort();
    for (what, mut p) in kinds {
        p.sort_unstable();
        eprintln!(
            "pauses, {what}: {} faults, median {:?}, longest {:?}",
            p.len(),
            p[p.len() / 2],
            p[p.len() - 1]
        );
    }

    // Every check run, what each finds reported at the end — a test that
    // stopped at the first would not say whether the others see it.
    let mut failures: Vec<String> = Vec::new();
    let counts = WRONG_COUNTS.lock().unwrap().clone();
    if !counts.is_empty() {
        failures.push(format!("wrong row counts: {counts:?}"));
    }
    // The bank: every total read the whole; the end's too, through every
    // server.
    let wrong = wrong.lock().unwrap();
    if !wrong.is_empty() {
        failures.push(format!(
            "bank: {} totals read wrong: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(5)]
        ));
    }
    for &p in &sql_ports {
        let r = until_ok(p, "SELECT count(*), sum(balance) FROM accounts", limit);
        let got = (int(&r[0][0]), int(&r[0][1]));
        if got != (ACCOUNTS, ACCOUNTS * EACH) {
            failures.push(format!("bank: the end's total through {p}: {got:?}"));
        }
    }
    // The lists: as read in the end, then checked.
    let planned = history.next.load(Ordering::Relaxed);
    assert!(
        active(planned).end <= lists,
        "{planned} appends reached past the {lists} lists made"
    );
    let last: HashMap<u64, Vec<u64>> = until_ok(
        sql_ports[0],
        &format!("SELECT k, v FROM lists WHERE k < {}", active(planned).end),
        limit,
    )
    .iter()
    .map(|row| {
        let l = match &row[1] {
            Value::Text(t) => t.split_whitespace().map(|x| x.parse().unwrap()).collect(),
            _ => Vec::new(),
        };
        (int(&row[0]) as u64, l)
    })
    .collect();
    let checked = self_check(&history, &last);
    if let Err(e) = &checked {
        failures.push(format!("lists: {e}"));
    }
    let committed = checked.clone().unwrap_or(0);
    let all = history.done.lock().unwrap().len();
    // The registers: each linearizable.
    let events = regs.events.lock().unwrap().clone();
    let used = regs.ops.load(Ordering::Relaxed).div_ceil(REG_OPS);
    assert!(used <= registers, "{used} registers used, {registers} made");
    let by_key = per_register(&events);
    let unknown: usize = by_key
        .values()
        .map(|ops| ops.iter().filter(|o| o.1.is_none()).count())
        .sum();
    let mut keys: Vec<u64> = by_key.keys().copied().collect();
    keys.sort_unstable();
    let bad: Vec<u64> = keys
        .iter()
        .copied()
        .filter(|k| !linearizable(0, &by_key[k]))
        .collect();
    if !bad.is_empty() {
        failures.push(format!("registers not linearizable: {bad:?}"));
        // Their histories, with the errors met, for the failure's reader.
        let errors = regs.errors.lock().unwrap();
        for k in &bad {
            eprintln!("---- register {k}");
            for e in events.iter().filter(|e| e.key == *k) {
                eprintln!("{:>10.3?} p{} {} {:?}", e.at, e.process, e.ty, e.op);
            }
            for (_, p, e) in errors.iter().filter(|e| e.0 == *k) {
                eprintln!("error p{p}: {e}");
            }
        }
    }
    eprintln!(
        "{} faults; {transfers} transfers; {all} list transactions, {committed} committed \
         ({} after the calm); {} register operations on {} registers ({unknown} unknown)",
        log.len(),
        committed.saturating_sub(ok_before),
        events.len() / 2,
        by_key.len()
    );
    if checked.is_ok() && committed <= ok_before {
        failures.push("lists: none committed once the faults were healed".into());
    }
    let (out, temp) = match std::env::var("ELLE_OUT") {
        Ok(d) => (PathBuf::from(d), false),
        Err(_) => (root.clone(), true),
    };
    std::fs::create_dir_all(&out).unwrap();
    let path = out.join(format!("jepsen-{seed}.edn"));
    let mut text = history.lines.lock().unwrap().join("\n");
    text.push('\n');
    std::fs::write(&path, text).unwrap();
    let reg_dir = out.join(format!("jepsen-{seed}-registers"));
    std::fs::create_dir_all(&reg_dir).unwrap();
    let mut files: Vec<PathBuf> = by_key
        .keys()
        .copied()
        .collect::<Vec<_>>()
        .iter()
        .map(|k| {
            let f = reg_dir.join(format!("register-{k}.edn"));
            std::fs::write(&f, knossos_edn(*k, &events)).unwrap();
            f
        })
        .collect();
    files.sort();
    if let Some(bad) = knossos(&files) {
        eprintln!(
            "Knossos (cas-register): {} histories, {} not linearizable",
            files.len(),
            bad.len()
        );
        if !bad.is_empty() {
            failures.push(format!("Knossos finds registers not linearizable: {bad:?}"));
        }
    }
    if let Some((valid, report)) = elle(&path, model) {
        eprintln!("Elle ({model}): {valid}");
        if !valid {
            let at = report.find("\"anomaly-types\"").unwrap_or(0);
            failures.push(format!(
                "Elle finds the history not {model} ({}): {}",
                path.display(),
                report[at..(at + 400).min(report.len())]
                    .split_whitespace()
                    .collect::<String>()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    drop(servers);
    if temp {
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The registers' histories as the checker takes them, on histories
/// whose verdict is known.
#[test]
fn the_register_check_tells_right_from_wrong() {
    use RegOp::*;
    // Two writes at once, a read of either after both: linearizable.
    let both = [
        (1, Some(4), Write(1)),
        (2, Some(3), Write(2)),
        (5, Some(6), Read(Some(1))),
    ];
    assert!(linearizable(0, &both));
    assert!(linearizable(
        0,
        &[
            (1, Some(4), Write(1)),
            (2, Some(3), Write(2)),
            (5, Some(6), Read(Some(2)))
        ]
    ));
    // A read of the old value once a write has completed: a stale read.
    assert!(!linearizable(
        0,
        &[(1, Some(2), Write(1)), (3, Some(4), Read(Some(0)))]
    ));
    // A value read that no one wrote.
    assert!(!linearizable(0, &[(1, Some(2), Read(Some(7)))]));
    // A read during the write: either value.
    assert!(linearizable(
        0,
        &[(1, Some(4), Write(1)), (2, Some(3), Read(Some(0)))]
    ));
    assert!(linearizable(
        0,
        &[(1, Some(4), Write(1)), (2, Some(3), Read(Some(1)))]
    ));
    // A value read back and forth: 1, then 0, then 1 again, while one
    // write of 1 runs — not linearizable.
    assert!(!linearizable(
        0,
        &[
            (1, Some(9), Write(1)),
            (2, Some(3), Read(Some(1))),
            (4, Some(5), Read(Some(0))),
        ]
    ));
    // An unknown write may have happened (seen later) or not (never seen).
    assert!(linearizable(
        0,
        &[(1, None, Write(5)), (3, Some(4), Read(Some(5)))]
    ));
    assert!(linearizable(
        0,
        &[(1, None, Write(5)), (3, Some(4), Read(Some(0)))]
    ));
    // ... but not seen, then unseen.
    assert!(!linearizable(
        0,
        &[
            (1, None, Write(5)),
            (3, Some(4), Read(Some(5))),
            (5, Some(6), Read(Some(0)))
        ]
    ));
    // Compare-and-set: from the value it names only; an unknown one that
    // found another value did nothing.
    assert!(linearizable(
        0,
        &[(1, Some(2), Cas(0, 3)), (3, Some(4), Read(Some(3)))]
    ));
    assert!(!linearizable(
        0,
        &[(1, Some(2), Cas(1, 3)), (3, Some(4), Read(Some(3)))]
    ));
    assert!(linearizable(
        0,
        &[(1, None, Cas(1, 3)), (3, Some(4), Read(Some(0)))]
    ));
    // Two compare-and-sets from the same value cannot both succeed.
    assert!(!linearizable(
        0,
        &[(1, Some(3), Cas(0, 1)), (2, Some(4), Cas(0, 2))]
    ));
}
