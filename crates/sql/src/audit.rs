// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The audit log (PLAN.md §M14.25): logins, DDL and every change of
//! access, always; statements as the database's settings ask; a hash
//! chain, so a gap or an edit shows.
//!
//! A record is in the catalog (`00 12 <seq>`, the chain's head at `00
//! 13`), written in the transaction of what it records — a statement rolled
//! back leaves none, a committed one always has one — and refused
//! statements, and failed logins, in a transaction of their own.
//!
//! The chain has one end, so what appends to it conflicts with every other
//! append since its snapshot.  A transaction that does something else as
//! well does not append ([`wait`]): it leaves its record beside the chain
//! (`00 13 02 …`, a key of its own), and the record is chained right after
//! the commit, in a transaction of its own ([`chain_waiting`]) — else a
//! login while a schema change was open ended it with `40001` (gh #78).
//! What a crash leaves waiting, the next append or the server's
//! maintenance chains.  Each
//! record's hash is SHA-256 over its fields and the previous record's hash;
//! [`check`] walks the chain (`nc_catalog.audit_chain`): numbers one after
//! another, each hash the previous one's successor, the head the last.
//! Only an administrator reads it (`nc_catalog.audit`).
//!
//! What is recorded: `login` (success or refusal, with the method, the
//! address and the rule), `ddl` (every statement that changes the catalog:
//! tables, types, roles, privileges, policies, tokens, rules, settings),
//! and with `audit_statements = all`, `audit_roles` (the statements of
//! these roles' members) or `audit_tables` (those that touch these
//! tables), `statement`.
//!
//! **Erasure** (PLAN.md §M14.24 R2b).  A record of version 2 — marked by
//! eight `ff` bytes before its fields, which a version 1 record (its
//! number first, little-endian) never starts with — is hashed over its
//! detail's SHA-256, not the detail itself, and keeps the detail apart: an
//! erasure ([`erase`]) blanks a detail that holds a subject's values and
//! the chain still holds, the digest showing what was there was not
//! changed, only removed.  A version 1 record's detail cannot be blanked
//! without breaking the chain; it is left as it is.

use std::cell::RefCell;
use std::collections::BTreeSet;

use nucleus_kv::KvTxn;

use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};

const RECORDS: [u8; 2] = [0x00, 0x12];
const HEAD: [u8; 2] = [0x00, 0x13];
/// Where the chain now starts: the last record its retention removed (its
/// number, its hash); none, the chain's start.  Beside the head, out of
/// the catalog's watched ranges as the head is.
const ANCHOR: [u8; 3] = [0x00, 0x13, 0x01];
/// What every change of the catalog writes, so that of two at once — a type
/// dropped, a table made of it — one meets the other and is tried again:
/// each reads what the other changes without writing it.  (Until 0.5.1 the
/// chain's head did that, unsaid.)
const CHANGED: [u8; 3] = [0x00, 0x13, 0x03];
/// The records committed and not chained yet: by time (its sign bit
/// flipped), then a count of the process's and eight random bytes.
pub(crate) const WAITING: [u8; 3] = [0x00, 0x13, 0x02];
/// What a retention record's detail says (`records 1 to 840 removed: …`).
const RETENTION: &str = "retention";
/// What a version 2 record starts with.
const V2: [u8; 8] = [0xff; 8];

/// A record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// Its number: 1, 2, …
    pub seq: u64,
    /// When (µs since 2000-01-01 UTC).
    pub at: i64,
    /// `login`, `ddl`, `statement`.
    pub kind: String,
    /// Whether it went through (a login admitted, a statement committed).
    pub ok: bool,
    /// The SQLSTATE of a refusal.
    pub code: String,
    /// Who logged in.
    pub session_user: String,
    /// Who acted.
    pub user: String,
    /// The connection.
    pub context: crate::access::Context,
    /// The access rule that admitted the session.
    pub rule: Option<String>,
    /// The statement's text, or what happened (empty once erased).
    pub detail: String,
    /// The detail's SHA-256 as written (a version 2 record's; empty for
    /// version 1, whose hash covers the detail itself).
    pub digest: Vec<u8>,
    /// The erasure that blanked the detail.
    pub erased: Option<u64>,
    /// The previous record's hash.
    pub prev: Vec<u8>,
    /// Its hash.
    pub hash: Vec<u8>,
}

/// Lower-case hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

fn record_key(seq: u64) -> Vec<u8> {
    let mut k = RECORDS.to_vec();
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

impl Record {
    /// Its fields, as hashed (all but the hash).
    fn fields(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(self.seq)
            .u64(self.at as u64)
            .str(&self.kind)
            .u8(u8::from(self.ok))
            .str(&self.code)
            .str(&self.session_user)
            .str(&self.user)
            .opt_str(
                self.context
                    .client_addr
                    .map(|a| crate::rules::host(a).host_text())
                    .as_deref(),
            )
            .str(&self.context.front_end)
            .str(&self.context.auth_method)
            .u8(u8::from(self.context.tls))
            .opt_str(self.rule.as_deref());
        if self.digest.is_empty() {
            w.str(&self.detail);
        } else {
            w.str(&hex(&self.digest));
        }
        w.str(&hex(&self.prev));
        w.0
    }

    /// Version 1: the fields, the hash.  Version 2: the marker, the
    /// fields' length and the fields, the detail and its erasure, the hash.
    fn encode(&self) -> Vec<u8> {
        let fields = self.fields();
        let mut b = Vec::with_capacity(fields.len() + self.detail.len() + 64);
        if self.digest.is_empty() {
            b.extend_from_slice(&fields);
        } else {
            b.extend_from_slice(&V2);
            b.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            b.extend_from_slice(&fields);
            let mut w = Writer::default();
            w.str(&self.detail).u64(self.erased.unwrap_or(0));
            b.extend_from_slice(&w.0);
        }
        b.extend_from_slice(&self.hash);
        b
    }

    fn decode(b: &[u8]) -> Result<Record> {
        if b.starts_with(&V2) {
            return Self::decode_v2(&b[V2.len()..]);
        }
        if b.len() < 32 {
            return Err(Error::internal("a malformed audit record"));
        }
        let (fields, hash) = b.split_at(b.len() - 32);
        Self::decode_fields(fields, hash, None)
    }

    fn decode_v2(b: &[u8]) -> Result<Record> {
        let bad = || Error::internal("a malformed audit record");
        let n = u32::from_le_bytes(b.get(..4).ok_or_else(bad)?.try_into().expect("4")) as usize;
        let fields = b.get(4..4 + n).ok_or_else(bad)?;
        let rest = &b[4 + n..];
        if rest.len() < 32 {
            return Err(bad());
        }
        let (apart, hash) = rest.split_at(rest.len() - 32);
        let mut r = Reader::new(apart);
        let detail = r.str()?;
        let erased = Some(r.u64()?).filter(|&e| e != 0);
        Self::decode_fields(fields, hash, Some((detail, erased)))
    }

    /// The fields as hashed; `apart`, a version 2 record's detail and
    /// erasure.
    fn decode_fields(
        fields: &[u8],
        hash: &[u8],
        apart: Option<(String, Option<u64>)>,
    ) -> Result<Record> {
        let mut r = Reader::new(fields);
        let seq = r.u64()?;
        let at = r.u64()? as i64;
        let kind = r.str()?;
        let ok = r.u8()? == 1;
        let code = r.str()?;
        let session_user = r.str()?;
        let user = r.str()?;
        let client_addr = r.opt_str()?.and_then(|a| a.parse().ok());
        let front_end = r.str()?;
        let auth_method = r.str()?;
        let tls = r.u8()? == 1;
        let rule = r.opt_str()?;
        let hashed = r.str()?;
        let (detail, digest, erased) = match apart {
            None => (hashed, Vec::new(), None),
            Some((detail, erased)) => (detail, unhex(&hashed), erased),
        };
        let prev = unhex(&r.str()?);
        Ok(Record {
            seq,
            at,
            kind,
            ok,
            code,
            session_user,
            user,
            context: crate::access::Context {
                client_addr,
                front_end,
                auth_method,
                tls,
                key_agreement: None,
            },
            rule,
            detail,
            digest,
            erased,
            prev,
            hash: hash.to_vec(),
        })
    }
}

/// A record where the chain cannot take it — on a replica, whose
/// database only its primary writes (PLAN.md §M17.5) — written to the
/// server's log instead.
pub fn to_log(r: &Record) {
    nucleus_platform::log!(
        "nucleus: audit (replica): {} {} by {} (session user {}){}{}: {}",
        r.kind,
        if r.ok { "ok" } else { "refused" },
        r.user,
        r.session_user,
        r.context
            .client_addr
            .map_or(String::new(), |a| format!(" from {a}")),
        if r.code.is_empty() {
            String::new()
        } else {
            format!(" ({})", r.code)
        },
        r.detail
    );
}

/// A turn at appending to database `instance`'s chain, for this process:
/// every append reads the chain's head and writes it, so appends at once
/// conflict, all but one tried again — twenty DDL statements at once, a
/// record each, failed `40001` one in three after twenty tries apiece.
/// Taken in turn they do not (as PostgreSQL's WAL insertion is a lock,
/// not a retry); another process's appends (a cluster's node) still
/// conflict and are tried again.  Sixteen turns shared by instance, so no
/// state is kept per database.
pub(crate) fn turn(instance: u64) -> std::sync::MutexGuard<'static, ()> {
    static TURNS: [std::sync::Mutex<()>; 16] = [const { std::sync::Mutex::new(()) }; 16];
    TURNS[(instance % 16) as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A turn for a DDL statement (`ddl_turn`): held while a try of it runs,
/// so this process's DDL goes one at a time.  Each that changes anything
/// writes the chain's head (and most the table ids' sequence): two at
/// once never both commit — one always ran again — and eight sessions
/// making tables of their own at once lost forty tries on a slow machine
/// (CI's musl runners).  Between a cluster's servers: `Kv::schema_turn`.
pub(crate) struct DdlTurn {
    line: &'static Line,
    ticket: u64,
}

/// Those who wait for a turn, first come first served, the first holding
/// it: a lock tried again every millisecond went to whoever asked as it
/// came free — the session that had just let it go — and one statement of
/// a busy server's waited as long as the others had any to run (gh #62).
type Line = std::sync::Mutex<std::collections::VecDeque<u64>>;

thread_local! {
    static IN_DDL_TURN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `ticket` out of `line`: its turn over, or not waited for longer.
fn leave(line: &Line, ticket: u64) {
    line.lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&t| t != ticket);
}

impl Drop for DdlTurn {
    fn drop(&mut self) {
        IN_DDL_TURN.with(|t| t.set(false));
        leave(self.line, self.ticket);
    }
}

/// This process's DDL turn for `instance` — none when this thread holds
/// one already (a statement inside another's), nor after waiting about
/// 30 s for it (it then runs beside the holder, as a first try does); the
/// statement's end, cancelled while it waits.
pub(crate) fn ddl_turn(instance: u64) -> Result<Option<DdlTurn>> {
    static LINES: [Line; 16] =
        [const { std::sync::Mutex::new(std::collections::VecDeque::new()) }; 16];
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if IN_DDL_TURN.with(std::cell::Cell::get) {
        return Ok(None);
    }
    let line = &LINES[(instance % 16) as usize];
    let ticket = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let first = |join: bool| {
        let mut l = line.lock().unwrap_or_else(|e| e.into_inner());
        if join {
            l.push_back(ticket);
        }
        l.front() == Some(&ticket)
    };
    let mut mine = first(true);
    // Counted, not timed (no clock on every target): 30 000 waits of 1 ms.
    for _ in 0..30_000 {
        if mine {
            IN_DDL_TURN.with(|t| t.set(true));
            return Ok(Some(DdlTurn { line, ticket }));
        }
        if let Err(e) = crate::budget::check_cancelled() {
            leave(line, ticket);
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        mine = first(false);
    }
    leave(line, ticket);
    Ok(None)
}

/// The chain's end: its last record's number and hash.
fn head(txn: &dyn KvTxn) -> Result<(u64, Vec<u8>)> {
    Ok(match txn.get(&HEAD)? {
        Some(h) if h.len() == 40 => (
            u64::from_be_bytes(h[..8].try_into().expect("8")),
            h[8..].to_vec(),
        ),
        _ => (0, vec![0; 32]),
    })
}

impl Record {
    /// The record after `(seq, prev)`, the chain's end; the end it makes.
    fn follow(&mut self, (seq, prev): (u64, Vec<u8>)) -> (u64, Vec<u8>) {
        self.seq = seq + 1;
        self.prev = prev;
        self.digest = nucleus_crypto::sha256(self.detail.as_bytes()).to_vec();
        self.erased = None;
        self.hash = nucleus_crypto::sha256(&self.fields()).to_vec();
        (self.seq, self.hash.clone())
    }
}

/// Appends `r` (its number, previous hash and hash filled in) in `txn`,
/// after the records waiting.  For a transaction that does nothing else
/// and is tried again: any other leaves its record waiting ([`wait`]).
pub fn append(txn: &mut dyn KvTxn, r: Record) -> Result<()> {
    chain(txn, Some(r)).map(drop)
}

/// Chains the records waiting, then `last`; how many.
fn chain(txn: &mut dyn KvTxn, last: Option<Record>) -> Result<u64> {
    let waiting = waiting(&*txn)?;
    if waiting.is_empty() && last.is_none() {
        return Ok(0);
    }
    if let Some(r) = &last {
        changed(txn, r)?;
    }
    let mut end = head(&*txn)?;
    let mut n = 0;
    let (keys, records): (Vec<_>, Vec<_>) = waiting.into_iter().unzip();
    for mut r in records.into_iter().chain(last) {
        end = r.follow(end);
        txn.put(&record_key(r.seq), &r.encode())?;
        n += 1;
    }
    for k in keys {
        txn.delete(&k)?;
    }
    let mut head = end.0.to_be_bytes().to_vec();
    head.extend_from_slice(&end.1);
    txn.put(&HEAD, &head)?;
    Ok(n)
}

/// Says that the catalog changed ([`CHANGED`]), where `r` records that.
fn changed(txn: &mut dyn KvTxn, r: &Record) -> Result<()> {
    if r.kind == "ddl" && r.ok {
        txn.put(&CHANGED, &r.at.to_be_bytes())?;
    }
    Ok(())
}

/// Leaves `r` waiting for the chain, in the transaction of what it
/// records: written with it or not at all, meeting no other record but a
/// change of the catalog's another one's ([`CHANGED`]).  Once
/// it has committed: [`chain_waiting`].
pub(crate) fn wait(kv: &dyn nucleus_kv::Kv, txn: &mut dyn KvTxn, mut r: Record) -> Result<()> {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut k = WAITING.to_vec();
    k.extend_from_slice(&((r.at as u64) ^ (1 << 63)).to_be_bytes());
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    k.extend_from_slice(&n.to_be_bytes());
    let mut own = [0; 8];
    kv.random_bytes(&mut own);
    k.extend_from_slice(&own);
    changed(txn, &r)?;
    // As the first of a chain, until it has its place.
    r.follow((0, vec![0; 32]));
    txn.put(&k, &r.encode())?;
    Ok(())
}

/// The records waiting, by their keys: the oldest first.
fn waiting(txn: &dyn KvTxn) -> Result<Vec<(Vec<u8>, Record)>> {
    let end = nucleus_kv::prefix_end(&WAITING).expect("audit prefix");
    let mut out = Vec::new();
    for e in txn.scan(
        std::ops::Bound::Included(&WAITING[..]),
        std::ops::Bound::Excluded(&end[..]),
    )? {
        let (k, v) = e?;
        out.push((k, Record::decode(&v)?));
    }
    Ok(out)
}

/// Chains the records waiting, in a transaction of its own; how many.
/// Those it cannot chain now — the database takes no writes any more, or
/// others' appends came before each try — wait for the next append.
pub fn chain_waiting(kv: &dyn nucleus_kv::Kv) -> Result<u64> {
    if kv.is_replica() {
        return Ok(0);
    }
    let mut attempt = 0;
    loop {
        // (A record committed is on disk already: its place in the chain
        // need not be waited for.)
        let done = {
            let _turn = turn(kv.instance());
            let mut txn = kv.begin_local()?;
            match chain(txn.as_mut(), None) {
                Ok(0) => return Ok(0),
                Ok(n) => txn.commit_unsynced().map(|_| n).map_err(Error::from),
                Err(e) => Err(e),
            }
        };
        match done {
            Err(e) if e.code == "40001" && attempt < 20 => {
                attempt += 1;
                kv.back_off(attempt);
            }
            r => return r,
        }
    }
}

/// A record of what `who` did now.
pub fn record_of(
    who: &crate::access::Who,
    kind: &str,
    ok: bool,
    code: &str,
    detail: &str,
) -> Record {
    Record {
        at: crate::datetime::clock().unwrap_or_default(),
        kind: kind.into(),
        ok,
        code: code.into(),
        session_user: who.session_user.clone(),
        user: who.user.clone(),
        context: who.context.clone(),
        rule: who.rule.clone(),
        detail: detail.into(),
        ..Record::default()
    }
}

/// Every record, in order (an administrator's): those waiting last, as
/// they would be chained now.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<Record>> {
    let mut out = chained(txn)?;
    let waiting = waiting(txn)?;
    if !waiting.is_empty() {
        let mut end = head(txn)?;
        for (_, mut r) in waiting {
            end = r.follow(end);
            out.push(r);
        }
    }
    Ok(out)
}

/// The chain's records, in order.
fn chained(txn: &dyn KvTxn) -> Result<Vec<Record>> {
    let end = nucleus_kv::prefix_end(&RECORDS).expect("audit prefix");
    let mut out = Vec::new();
    for e in txn.scan(
        std::ops::Bound::Included(&RECORDS[..]),
        std::ops::Bound::Excluded(&end[..]),
    )? {
        out.push(Record::decode(&e?.1)?);
    }
    Ok(out)
}

/// Blanks, as erasure `erasure`, the details of version 2 records that
/// hold one of `values` (each record's digest and hash stay: the chain
/// holds).  The number of records blanked.
pub fn erase(txn: &mut dyn KvTxn, erasure: u64, values: &[String]) -> Result<u64> {
    if values.is_empty() {
        return Ok(0);
    }
    chain(txn, None)?;
    let mut n = 0;
    for mut r in chained(&*txn)? {
        if r.digest.is_empty()
            || r.erased.is_some()
            || !values.iter().any(|v| r.detail.contains(v.as_str()))
        {
            continue;
        }
        r.detail.clear();
        r.erased = Some(erasure);
        txn.put(&record_key(r.seq), &r.encode())?;
        n += 1;
    }
    Ok(n)
}

/// What a record's erasure is when a restore blanked its detail, the key
/// it was sealed with in the backup destroyed (PLAN.md §M14.24 R6).
pub const KEY_DESTROYED: u64 = u64::MAX;

/// A version 2 record's detail apart (a backup seals it, §M14.24 R6): the
/// record with its detail blank, and the detail.  `None` for a record of
/// version 1 (whose hash covers the detail), one erased, or none at all.
pub(crate) fn split_detail(b: &[u8]) -> Result<Option<(Vec<u8>, String)>> {
    let mut r = Record::decode(b)?;
    if r.digest.is_empty() || r.erased.is_some() || r.detail.is_empty() {
        return Ok(None);
    }
    let detail = std::mem::take(&mut r.detail);
    Ok(Some((r.encode(), detail)))
}

/// [`split_detail`] undone: the detail put back, or — `None`, its key
/// destroyed — the record left blank, erased by [`KEY_DESTROYED`] (the
/// chain still holds: a version 2 record's hash covers the detail's
/// digest).
pub(crate) fn join_detail(blank: &[u8], detail: Option<String>) -> Result<Vec<u8>> {
    let mut r = Record::decode(blank)?;
    match detail {
        Some(d) => r.detail = d,
        None => r.erased = Some(KEY_DESTROYED),
    }
    Ok(r.encode())
}

/// The key ranges of the records, chained and waiting (an erasure's
/// scrub).
pub fn records_ranges() -> [(Vec<u8>, Vec<u8>); 2] {
    [&RECORDS[..], &WAITING[..]]
        .map(|p| (p.to_vec(), nucleus_kv::prefix_end(p).expect("audit prefix")))
}

/// The chain's start: the records removed before it, the last one's hash
/// (zeros when none was).
fn anchor(txn: &dyn KvTxn) -> Result<(u64, Vec<u8>)> {
    Ok(match txn.get(&ANCHOR)? {
        Some(a) if a.len() == 40 => (
            u64::from_be_bytes(a[..8].try_into().expect("8")),
            a[8..].to_vec(),
        ),
        _ => (0, vec![0; 32]),
    })
}

/// What a retention record says it removed through.
fn removed_through(detail: &str) -> Option<u64> {
    detail
        .strip_prefix("records ")?
        .split(' ')
        .nth(2)?
        .parse()
        .ok()
}

/// The most records one transaction of [`prune`] removes.
const PRUNE_BATCH: usize = 10_000;

/// Removes the records written before `cutoff` (µs since 2000-01-01 UTC),
/// oldest first, at most [`PRUNE_BATCH`] — never the newest — and records
/// that it did at `now`, saying `why` (the setting), as a `retention`
/// record: the chain then starts after the last removed (its anchor,
/// `00 13 01`), and [`check`] holds.  The records removed.
pub fn prune(txn: &mut dyn KvTxn, cutoff: i64, now: i64, why: &str) -> Result<u64> {
    let (removed, _) = anchor(&*txn)?;
    let end = nucleus_kv::prefix_end(&RECORDS).expect("audit prefix");
    let mut gone: Vec<Record> = Vec::new();
    let mut newest = false;
    {
        let from = record_key(removed + 1);
        let mut scan = txn.scan(
            std::ops::Bound::Included(&from[..]),
            std::ops::Bound::Excluded(&end[..]),
        )?;
        for e in scan.by_ref() {
            let r = Record::decode(&e?.1)?;
            if r.at >= cutoff || gone.len() == PRUNE_BATCH {
                newest = true;
                break;
            }
            gone.push(r);
        }
        // The newest record stays (the head's): what follows it needs
        // the hash it chains from.
        if !newest {
            gone.pop();
        }
    }
    let (Some(first), Some(last)) = (gone.first(), gone.last()) else {
        return Ok(0);
    };
    let (first, last_seq, last_hash) = (first.seq, last.seq, last.hash.clone());
    for r in &gone {
        txn.delete(&record_key(r.seq))?;
    }
    let mut a = last_seq.to_be_bytes().to_vec();
    a.extend_from_slice(&last_hash);
    txn.put(&ANCHOR, &a)?;
    let mut r = record_of(
        &crate::access::Who::system(),
        RETENTION,
        true,
        "",
        &format!("records {first} to {last_seq} removed: {why}"),
    );
    r.at = now;
    append(txn, r)?;
    Ok(gone.len() as u64)
}

/// Applies the database's `audit_retention` at `now` (µs since
/// 2000-01-01 UTC): the records older removed, [`PRUNE_BATCH`] a
/// transaction, each tried again on a conflict (`infinity`: none).  On a
/// primary (a replica's go with its primary's commits).  The records
/// removed.  First, whatever the retention, the records a crash left
/// waiting are chained.
pub fn apply_retention(kv: &std::sync::Arc<dyn nucleus_kv::Kv>, now: i64) -> Result<u64> {
    chain_waiting(&**kv)?;
    let keep = {
        let txn = kv.begin(nucleus_kv::TxnOptions::read_only())?;
        crate::dbsettings::get(&*txn, "audit_retention")?
    };
    if keep.eq_ignore_ascii_case("infinity") {
        return Ok(0);
    }
    let cutoff = now.saturating_sub(crate::dbsettings::duration(&keep)?);
    let why = format!("older than {keep} (audit_retention)");
    let mut total = 0;
    loop {
        let mut attempt = 0;
        let n = loop {
            let held = turn(kv.instance());
            let mut txn = kv.begin(nucleus_kv::TxnOptions::default())?;
            match prune(txn.as_mut(), cutoff, now, &why).and_then(|n| {
                txn.commit()?;
                Ok(n)
            }) {
                Err(e) if e.code == "40001" && attempt < 40 => {
                    drop(held);
                    attempt += 1;
                    kv.back_off(attempt);
                }
                done => break done?,
            }
        };
        total += n;
        if n < PRUNE_BATCH as u64 {
            return Ok(total);
        }
    }
}

/// What [`check`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chain {
    /// The records.
    pub records: u64,
    /// The records before them a retention removed (`audit_retention`).
    pub removed: u64,
    /// Whether the chain holds.
    pub intact: bool,
    /// The first record where it does not (or the head, `records + 1`).
    pub broken_at: Option<u64>,
    /// Why.
    pub problem: Option<String>,
}

/// Walks the chain.
pub fn check(txn: &dyn KvTxn) -> Result<Chain> {
    let records = chained(txn)?;
    let broken = |at: u64, why: &str| Chain {
        records: records.len() as u64,
        removed: 0,
        intact: false,
        broken_at: Some(at),
        problem: Some(why.into()),
    };
    let (removed, mut prev) = anchor(txn)?;
    let broken = |at: u64, why: &str| Chain {
        removed,
        ..broken(at, why)
    };
    for (i, r) in records.iter().enumerate() {
        let want = removed + i as u64 + 1;
        if r.seq != want {
            return Ok(broken(want, "a record is missing"));
        }
        if r.prev != prev {
            return Ok(broken(r.seq, "it does not follow the record before it"));
        }
        if nucleus_crypto::sha256(&r.fields()).to_vec() != r.hash {
            return Ok(broken(r.seq, "it was changed"));
        }
        // A detail kept must be the one hashed; an erased one is empty.
        if !r.digest.is_empty()
            && match r.erased {
                None => nucleus_crypto::sha256(r.detail.as_bytes())[..] != r.digest[..],
                Some(_) => !r.detail.is_empty(),
            }
        {
            return Ok(broken(r.seq, "it was changed"));
        }
        prev = r.hash.clone();
    }
    let last = removed + records.len() as u64;
    let head = txn.get(&HEAD)?;
    let ends = match &head {
        Some(h) if h.len() == 40 => {
            u64::from_be_bytes(h[..8].try_into().expect("8")) == last && h[8..] == prev[..]
        }
        None => records.is_empty() && removed == 0,
        _ => false,
    };
    if !ends {
        return Ok(broken(
            last + 1,
            "the last records are missing (the head names more)",
        ));
    }
    // Records removed only by a retention that says so: its record (the
    // newest — each removal writes one after what it removed) names the
    // chain's start.
    if removed > 0 {
        let said = records
            .iter()
            .rev()
            .find(|r| r.kind == RETENTION)
            .map(|r| (r.seq, removed_through(&r.detail)));
        match said {
            Some((_, Some(n))) if n == removed => {}
            // Erased (its detail blanked): what it said is not known.
            Some((_, None)) => {}
            Some((seq, Some(_))) => {
                return Ok(broken(seq, "it does not name the chain's start"));
            }
            None => {
                return Ok(broken(
                    removed + 1,
                    "records were removed without a retention record",
                ));
            }
        }
    }
    Ok(Chain {
        records: records.len() as u64,
        removed,
        intact: true,
        broken_at: None,
        problem: None,
    })
}

// ------------------------------------------------- what a statement touched

thread_local! {
    static TOUCHED: RefCell<Option<BTreeSet<String>>> = const { RefCell::new(None) };
    /// The places of foreign data the statement read (PLAN.md §M24.5 Y3),
    /// and the last ended statement's.
    static SOURCES: RefCell<Option<BTreeSet<String>>> = const { RefCell::new(None) };
    static LAST_SOURCES: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    /// A read being recorded (PLAN.md §M14.24 R5): the tables its checks
    /// looked at, and the commit its transaction read.
    static READ: RefCell<Option<(BTreeSet<String>, Option<String>)>> = const { RefCell::new(None) };
    /// What the statement read of other databases of the server.
    static BESIDE: RefCell<Vec<Beside>> = const { RefCell::new(Vec::new()) };
}

/// What a statement read of another database: for its audit log.
pub(crate) struct Beside {
    pub(crate) kv: std::sync::Arc<dyn nucleus_kv::Kv>,
    pub(crate) who: std::sync::Arc<crate::access::Who>,
    /// The tables its checks looked at.
    pub(crate) tables: BTreeSet<String>,
}

/// `f`, run in database `name`, whose store is `kv`, as `who`: the tables
/// its checks look at are that database's, noted for its log
/// ([`end_beside`]); the statement's own notes name the database.
pub(crate) fn beside<T>(
    name: &str,
    kv: &std::sync::Arc<dyn nucleus_kv::Kv>,
    who: &std::sync::Arc<crate::access::Who>,
    f: impl FnOnce() -> T,
) -> T {
    read_from(&format!("database {name}"));
    let outer = TOUCHED.with(|t| t.replace(Some(BTreeSet::new())));
    let read = READ.with(|r| r.take());
    let out = f();
    let tables = TOUCHED.with(|t| t.replace(outer)).unwrap_or_default();
    READ.with(|r| *r.borrow_mut() = read);
    BESIDE.with(|b| {
        let mut b = b.borrow_mut();
        match b.iter_mut().find(|b| b.kv.instance() == kv.instance()) {
            Some(b) => b.tables.extend(tables),
            None => b.push(Beside {
                kv: kv.clone(),
                who: who.clone(),
                tables,
            }),
        }
    });
    out
}

/// What the ended statement read of other databases.
pub(crate) fn end_beside() -> Vec<Beside> {
    BESIDE.with(|b| b.take())
}

/// Whether the running statement reached another database.
pub(crate) fn was_beside() -> bool {
    BESIDE.with(|b| !b.borrow().is_empty())
}

/// Starts noting what the next statement reads, for a read record.
pub(crate) fn begin_read() {
    READ.with(|r| *r.borrow_mut() = Some((BTreeSet::new(), None)));
}

/// The commit the statement's transaction reads (noted when reading).
pub(crate) fn read_at(ts: impl std::fmt::Display) {
    READ.with(|r| {
        if let Some((_, at)) = r.borrow_mut().as_mut() {
            *at = Some(ts.to_string());
        }
    });
}

/// What was noted since [`begin_read`]: the tables and the commit.
pub(crate) fn end_read() -> Option<(BTreeSet<String>, Option<String>)> {
    READ.with(|r| r.borrow_mut().take())
}

/// A read record's detail (`kind = 'read'`): its request id, the commit
/// read, the tables, the ids returned, the parameters and the statement,
/// a line each.
pub(crate) fn read_detail(
    request: &str,
    at: &str,
    tables: &BTreeSet<String>,
    ids: &[String],
    params: &str,
    statement: &str,
) -> String {
    let one_line = |s: &str| s.replace(['\n', '\r'], " ");
    format!(
        "request: {}\nas of commit: {at}\ntables: {}\nids: {}\nparameters: {}\nstatement: {}",
        one_line(request),
        tables.iter().cloned().collect::<Vec<_>>().join(", "),
        ids.join(", "),
        one_line(params),
        one_line(statement),
    )
}

/// A read record's detail taken apart: request, commit, tables, ids,
/// parameters, statement (`None`: not one, or erased).
pub(crate) fn read_fields(detail: &str) -> Option<[String; 6]> {
    let mut lines = detail.splitn(6, '\n');
    let mut field = |name: &str| -> Option<String> {
        lines
            .next()?
            .strip_prefix(name)?
            .strip_prefix(": ")
            .map(str::to_string)
    };
    Some([
        field("request")?,
        field("as of commit")?,
        field("tables")?,
        field("ids")?,
        field("parameters")?,
        field("statement")?,
    ])
}

/// Starts noting the tables the next statement's checks look at.
pub fn begin_statement() {
    TOUCHED.with(|t| *t.borrow_mut() = Some(BTreeSet::new()));
    SOURCES.with(|s| *s.borrow_mut() = Some(BTreeSet::new()));
}

/// A place of foreign data read (a file, a pattern, a URL — its query
/// and any user and password before its host left out, which may hold
/// a key —, a server's address).
pub fn read_from(location: &str) {
    let shown = shown_place(location);
    SOURCES.with(|s| {
        if let Some(set) = s.borrow_mut().as_mut() {
            set.insert(shown);
        }
    });
}

/// A place as it is shown: what of a URL may hold a key left out.
pub(crate) fn shown_place(location: &str) -> String {
    match location.split_once("://") {
        Some((scheme, rest)) => {
            let rest = rest.split(['?', '#']).next().unwrap_or(rest);
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
            format!("{scheme}://{host}{path}")
        }
        None => location.to_string(),
    }
}

/// The places the last ended statement read.
pub fn sources() -> BTreeSet<String> {
    LAST_SOURCES.with(|s| s.borrow().clone())
}

/// A statement's detail with the places it read named after it.
pub fn with_sources(detail: String) -> String {
    let read = sources();
    if read.is_empty() {
        return detail;
    }
    const SHOWN: usize = 20;
    let mut list: Vec<&str> = read.iter().take(SHOWN).map(String::as_str).collect();
    let more = read.len().saturating_sub(SHOWN);
    let more = (more > 0).then(|| format!("… and {more} more"));
    list.extend(more.as_deref());
    format!("{detail}\n-- read: {}", list.join(", "))
}

/// A table a privilege check looked at.
pub fn touched(table: &str) {
    TOUCHED.with(|t| {
        if let Some(set) = t.borrow_mut().as_mut() {
            set.insert(table.to_string());
        }
    });
    READ.with(|r| {
        if let Some((set, _)) = r.borrow_mut().as_mut() {
            set.insert(table.to_string());
        }
    });
}

/// `f` run noting the tables its checks look at, apart from what the
/// statement around it notes (which notes them too): those tables (a
/// live query's, PLAN.md §M16.6 S2).
pub(crate) fn noting<T>(f: impl FnOnce() -> T) -> (T, BTreeSet<String>) {
    let outer = TOUCHED.with(|t| t.borrow_mut().replace(BTreeSet::new()));
    let r = f();
    let mine = TOUCHED.with(|t| {
        let mut t = t.borrow_mut();
        let mine = t.take().unwrap_or_default();
        *t = outer.map(|mut o| {
            o.extend(mine.iter().cloned());
            o
        });
        mine
    });
    (r, mine)
}

/// The tables noted so far (none when not noting).
pub(crate) fn noted() -> BTreeSet<String> {
    TOUCHED.with(|t| t.borrow().clone().unwrap_or_default())
}

/// The tables noted since [`begin_statement`].
pub fn end_statement() -> BTreeSet<String> {
    let read = SOURCES.with(|s| s.borrow_mut().take().unwrap_or_default());
    LAST_SOURCES.with(|s| *s.borrow_mut() = read);
    TOUCHED.with(|t| t.borrow_mut().take().unwrap_or_default())
}

/// Whether the database's settings ask for statements like this one to be
/// recorded: `audit_statements = all`, a role of `audit_roles` acting (or
/// one the actor is a member of), a table of `audit_tables` touched.
pub fn wanted(
    txn: &dyn KvTxn,
    who: &crate::access::Who,
    tables: &BTreeSet<String>,
) -> Result<bool> {
    if crate::dbsettings::get(txn, "audit_statements")? == "all" {
        return Ok(true);
    }
    // Each list's names, read in place (an empty list — the usual —
    // asks for nothing).
    fn names(list: &str) -> impl Iterator<Item = &str> {
        list.split(',').map(str::trim).filter(|s| !s.is_empty())
    }
    for r in names(&crate::dbsettings::get(txn, "audit_roles")?) {
        if crate::roles::is_member(txn, &who.user, r)? {
            return Ok(true);
        }
    }
    if names(&crate::dbsettings::get(txn, "audit_tables")?).any(|t| tables.contains(t)) {
        return Ok(true);
    }
    let watched = crate::dbsettings::get(txn, "audit_sources")?;
    if watched.is_empty() {
        return Ok(false);
    }
    let read = sources();
    Ok(names(&watched).any(|p| read.iter().any(|r| crate::foreign::under(r, p))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(detail: &str) -> Record {
        Record {
            seq: 255,
            at: 7,
            kind: "statement".into(),
            ok: true,
            session_user: "u".into(),
            user: "u".into(),
            detail: detail.into(),
            prev: vec![1; 32],
            ..Record::default()
        }
    }

    #[test]
    fn version_1_records_read_as_written() {
        // A version 1 record: its fields (the detail among them), its hash.
        let mut r = record("INSERT INTO t VALUES ('x')");
        r.hash = nucleus_crypto::sha256(&r.fields()).to_vec();
        let mut b = r.fields();
        b.extend_from_slice(&r.hash);
        assert_eq!(r.encode(), b);
        assert_eq!(Record::decode(&b).unwrap(), r);
    }

    #[test]
    fn version_2_records_hash_the_detail_s_digest() {
        let mut r = record("INSERT INTO t VALUES ('x')");
        r.digest = nucleus_crypto::sha256(r.detail.as_bytes()).to_vec();
        r.hash = nucleus_crypto::sha256(&r.fields()).to_vec();
        let b = r.encode();
        assert!(b.starts_with(&V2));
        assert_eq!(Record::decode(&b).unwrap(), r);
        // Blanked, the hashed fields are the same.
        let mut e = r.clone();
        e.detail.clear();
        e.erased = Some(3);
        assert_eq!(e.fields(), r.fields());
        assert_eq!(Record::decode(&e.encode()).unwrap(), e);
    }

    /// Records left waiting by a crash between a commit and its records'
    /// chaining: read in their order, chained by the next append or the
    /// maintenance, erased as the others are, and never lost or twice.
    #[test]
    fn records_waiting_are_read_chained_and_erased() {
        use nucleus_kv::{Database, Kv, Options, TxnOptions};
        let kv: std::sync::Arc<dyn Kv> =
            std::sync::Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
        let at = |detail: &str, at: i64| Record {
            at,
            ..record(detail)
        };
        let begin = || kv.begin(TxnOptions::default()).unwrap();
        let details = || -> Vec<(u64, String)> {
            let all = all(&*begin()).unwrap();
            all.into_iter().map(|r| (r.seq, r.detail)).collect()
        };
        let said = |s: &[&str]| -> Vec<(u64, String)> {
            (1..).zip(s.iter().map(|s| s.to_string())).collect()
        };
        let mut t = begin();
        append(t.as_mut(), at("first", 1)).unwrap();
        t.commit().unwrap();
        // One before 2000 too: times are signed.
        for (d, when) in [("late", 9), ("alice", 5), ("old", -3)] {
            let mut t = begin();
            wait(&*kv, t.as_mut(), at(d, when)).unwrap();
            t.commit().unwrap();
        }
        // One rolled back leaves none.
        let mut t = begin();
        wait(&*kv, t.as_mut(), at("never", 6)).unwrap();
        drop(t);
        let four = said(&["first", "old", "alice", "late"]);
        assert_eq!(details(), four);
        let c = check(&*begin()).unwrap();
        assert!(c.intact && c.records == 1, "{c:?}");
        // As read, so chained.
        assert_eq!(chain_waiting(&*kv).unwrap(), 3);
        assert_eq!(chain_waiting(&*kv).unwrap(), 0);
        assert_eq!(details(), four);
        let c = check(&*begin()).unwrap();
        assert!(c.intact && c.records == 4, "{c:?}");
        // An append takes those before it along; an erasure reaches them.
        let mut t = begin();
        wait(&*kv, t.as_mut(), at("of alice", 10)).unwrap();
        t.commit().unwrap();
        let mut t = begin();
        assert_eq!(erase(t.as_mut(), 7, &["alice".to_string()]).unwrap(), 2);
        append(t.as_mut(), at("last", 11)).unwrap();
        t.commit().unwrap();
        assert_eq!(details(), said(&["first", "old", "", "late", "", "last"]));
        let c = check(&*begin()).unwrap();
        assert!(c.intact && c.records == 6, "{c:?}");
        assert!(waiting(&*begin()).unwrap().is_empty());
    }
}
