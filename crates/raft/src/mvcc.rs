// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Versions, intents, read marks and transaction records on ranges
//! (PLAN.md §M21 T2–T6, D29).
//!
//! A range's plain keys hold one value each (§M19's key-value store, the
//! driver's records).  A transaction's keys are kept apart, under
//! [`MVCC`] (`00 25`, below every range's span, as the ranges' local
//! keys are): for each client key `k`,
//!
//! - its **versions** — the value as of each commit timestamp, newest
//!   first (a deletion as none);
//! - at most one **intent**: a provisional value written by a
//!   transaction not yet resolved, naming it, its timestamp and its
//!   record's key (CockroachDB's write intents);
//! - its **read mark**: the highest timestamp it was read at, and by
//!   which transaction — a write by another at or below it would change
//!   what that read saw, so it is pushed above it (CockroachDB's
//!   timestamp cache, kept here in the range's state through its log, so
//!   a new leader has it);
//! - and, beside a transaction's *anchor* key (the first it wrote), the
//!   transaction's **record**: pending, staging, committed or aborted.
//!
//! A range's scans mark the whole range instead, its *scan floor*
//! ([`crate::range::Range::floor`]): coarser, but a scan's gaps — keys
//! not there yet — are covered too.
//!
//! Keys are laid out so one range's are one span:
//! `00 25 · esc(k) · 00 01 · kind · …`, `esc` writing a `00` byte as
//! `00 ff` (order-preserving and prefix-free — the memcomparable
//! encoding of MySQL's and FoundationDB's tuple layer), kind `00` the
//! intent, `01` a version (`!ts`, so newest first), `02` a record, `03`
//! the read mark.  Keys `[a, b)` are then `[00 25 · body(a),
//! 00 25 · body(b))` ([`span`]).
//!
//! **Collection** (gh #61).  Versions no read may ask for any more are
//! removed by a command of the log, [`TxnOp::Collect`]: it raises the
//! range's *threshold* ([`crate::range::Range::gone`]) and, of the keys it
//! names, deletes every version older than the newest at or below it (that
//! one too if it is a deletion).  Below the threshold nothing is read or
//! written any more, on any member: a read there is told to move above it,
//! a refresh from below fails, a write is too old ([`below`]) — so which
//! versions went is never seen.  The threshold must be no later than a
//! timestamp the cluster's source gave out already: it pushes writes above
//! it, and one pushed past what an oracle has given would come after
//! transactions that begin later.  How far behind that it is (the sender
//! of [`Collect`](TxnOp::Collect) decides) is only how long a transaction
//! may run and how far back `AS OF` reads.  The
//! idea is CockroachDB's GC threshold (and TiKV's safe point).
//!
//! **Records too** (gh #64).  An ended transaction's record goes with a
//! [`Collect`](TxnOp::Collect) that names it, once its rank and its
//! timestamp are at or below the threshold — a committed one only when
//! none of its intents stands any more, which its writes, kept in it once
//! committed ([`Record::writes`]), let the sender find out
//! ([`crate::txn::settle`]).  What a record told, the threshold tells from
//! then on ([`forgotten`]): of a transaction ranked at or below it with no
//! record, a stage still on its way is refused — so one aborted never
//! commits —, whoever meets an intent of it takes it for aborted, as no
//! committed one has any left, and its own coordinator, asking how it
//! ended, is told that nothing is known.
//!
//! Nothing here is replicated by itself: the range's state machine
//! applies these as its log's commands, so every member holds the same.

use std::ops::Bound;

use nucleus_kv::{KvTxn, Result};

use crate::codec::{Reader, Writer};
use crate::time::Hybrid;

/// The keyspace of versions, intents, marks and records.
pub const MVCC: &[u8] = &[0x00, 0x25];
const MVCC_END: &[u8] = &[0x00, 0x26];

const INTENT: u8 = 0x00;
const VERSION: u8 = 0x01;
const RECORD: u8 = 0x02;
const MARK: u8 = 0x03;

/// A transaction's id (random, 128 bits; never 0).
pub type TxnId = u128;

/// A key and its value.
pub type Row = (Vec<u8>, Vec<u8>);

/// A write: a key and its value (`None`: deleted).
pub type Put = (Vec<u8>, Option<Vec<u8>>);

/// `k` escaped, without its terminator: `00` as `00 ff`.
fn body(k: &[u8], out: &mut Vec<u8>) {
    for &b in k {
        out.push(b);
        if b == 0 {
            out.push(0xff);
        }
    }
}

/// `00 25 · esc(k) · 00 01 · kind`.
fn kind_key(k: &[u8], kind: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(MVCC.len() + k.len() + 28);
    out.extend_from_slice(MVCC);
    body(k, &mut out);
    out.extend_from_slice(&[0x00, 0x01, kind]);
    out
}

fn version_key(k: &[u8], ts: Hybrid) -> Vec<u8> {
    let mut out = kind_key(k, VERSION);
    out.extend_from_slice(&(!ts.raw()).to_be_bytes());
    out
}

fn record_key(anchor: &[u8], txn: TxnId) -> Vec<u8> {
    let mut out = kind_key(anchor, RECORD);
    out.extend_from_slice(&txn.to_be_bytes());
    out
}

/// Past every entry of key `k`, before the next key's (stored keys).
pub(crate) fn after(k: &[u8]) -> Vec<u8> {
    kind_key(k, 0xff)
}

/// The first client key after `k`: where a scan goes on after a row.
pub fn successor(k: &[u8]) -> Vec<u8> {
    let mut next = Vec::with_capacity(k.len() + 1);
    next.extend_from_slice(k);
    next.push(0);
    next
}

/// The client key an entry's stored key is of.
fn split_key(stored: &[u8]) -> Option<Vec<u8>> {
    let rest = stored.strip_prefix(MVCC)?;
    let mut k = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        match (rest[i], rest.get(i + 1)) {
            (0, Some(0xff)) => {
                k.push(0);
                i += 2;
            }
            (0, Some(0x01)) => return Some(k),
            (0, _) => return None,
            (b, _) => {
                k.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Where the entries of client keys `[start, end)` are (`end` `None`: to
/// the last key).
pub fn span(start: &[u8], end: Option<&[u8]>) -> (Vec<u8>, Vec<u8>) {
    let mut s = MVCC.to_vec();
    body(start, &mut s);
    let e = match end {
        Some(end) => {
            let mut e = MVCC.to_vec();
            body(end, &mut e);
            e
        }
        None => MVCC_END.to_vec(),
    };
    (s, e)
}

/// The first client key at or after `from` (a stored key) below `to`
/// that has entries.
fn next_key(t: &dyn KvTxn, from: &[u8], to: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut it = t.scan(Bound::Included(from), Bound::Excluded(to))?;
    match it.next() {
        None => Ok(None),
        Some(kv) => Ok(Some(split_key(&kv?.0).ok_or_else(|| corrupt("entry"))?)),
    }
}

/// The highest timestamp something was read at, and by which
/// transaction (0: by none, or by several).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mark {
    #[allow(missing_docs)]
    pub ts: Hybrid,
    #[allow(missing_docs)]
    pub txn: TxnId,
}

impl Mark {
    /// Raised by a read at `ts` by `txn` (0: none); whether it changed.
    pub fn raise(&mut self, ts: Hybrid, txn: TxnId) -> bool {
        if ts > self.ts {
            *self = Mark { ts, txn };
            true
        } else if ts == self.ts && self.txn != txn && self.txn != 0 {
            self.txn = 0;
            true
        } else {
            false
        }
    }

    /// Where a write at `ts` by `txn` must go to stay above the reads:
    /// `ts`, or just above the mark (a transaction's own read at its
    /// timestamp is not in its way).
    pub fn push(&self, ts: Hybrid, txn: TxnId) -> Hybrid {
        if self.ts > ts || (self.ts == ts && ts != Hybrid::ZERO && (self.txn != txn || txn == 0)) {
            self.ts.next()
        } else {
            ts
        }
    }

    pub(crate) fn write(&self, w: &mut Writer) {
        w.u64(self.ts.raw());
        id(w, self.txn);
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            ts: Hybrid::from_raw(r.u64()?),
            txn: read_id(r)?,
        })
    }
}

/// A provisional value: written by transaction `txn` at `ts`, its record
/// beside `anchor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent {
    #[allow(missing_docs)]
    pub txn: TxnId,
    #[allow(missing_docs)]
    pub ts: Hybrid,
    /// The key its record is beside.
    pub anchor: Vec<u8>,
    /// The value (`None`: the key deleted).
    pub value: Option<Vec<u8>>,
}

fn id(w: &mut Writer, t: TxnId) {
    w.bytes(&t.to_be_bytes());
}

fn read_id(r: &mut Reader<'_>) -> Option<TxnId> {
    Some(TxnId::from_be_bytes(r.bytes()?.try_into().ok()?))
}

impl Intent {
    fn write(&self, w: &mut Writer) {
        id(w, self.txn);
        w.u64(self.ts.raw());
        w.bytes(&self.anchor);
        value(w, self.value.as_deref());
    }

    fn read(r: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            txn: read_id(r)?,
            ts: Hybrid::from_raw(r.u64()?),
            anchor: r.bytes()?.to_vec(),
            value: read_value(r)?,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        self.write(&mut w);
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let i = Self::read(&mut r)?;
        r.done().then_some(i)
    }
}

fn value(w: &mut Writer, v: Option<&[u8]>) {
    match v {
        None => w.u8(0),
        Some(v) => {
            w.u8(1);
            w.bytes(v);
        }
    }
}

fn read_value(r: &mut Reader<'_>) -> Option<Option<Vec<u8>>> {
    match r.u8()? {
        0 => Some(None),
        1 => Some(Some(r.bytes()?.to_vec())),
        _ => None,
    }
}

fn keys(w: &mut Writer, ks: &[Vec<u8>]) {
    w.u32(u32::try_from(ks.len()).expect("fewer"));
    for k in ks {
        w.bytes(k);
    }
}

fn read_keys(r: &mut Reader<'_>) -> Option<Vec<Vec<u8>>> {
    (0..r.u32()?).map(|_| Some(r.bytes()?.to_vec())).collect()
}

/// A transaction's state, as its record holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Running: its intents are not yet values.
    Pending,
    /// Committing in parallel (§M21 T6): committed at its timestamp once
    /// every key listed holds its intent at or below it — the commit's
    /// last writes and this record were sent at once.
    Staging(Vec<Vec<u8>>),
    /// Committed at its timestamp: its intents are values as of it.
    Committed,
    /// Aborted: its intents are nothing.
    Aborted,
}

/// A transaction's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    #[allow(missing_docs)]
    pub status: Status,
    /// Pending, its rank; staging, the commit's it stages; committed,
    /// the commit's.
    pub ts: Hybrid,
    /// Its rank: the timestamp its first attempt began at (wound-wait's
    /// age, kept through retries).
    pub rank: Hybrid,
    /// When its coordinator last said it is alive.
    pub heartbeat: Hybrid,
    /// Committed, the keys it wrote: for who removes the record, to see
    /// that none of its intents is left (gh #64).  Kept in the store
    /// alone (never in an answer), and only by a range with a threshold
    /// ([`crate::range::Range::gone`]): every member reads this form then.
    /// Empty: not known.
    pub writes: Vec<Vec<u8>>,
}

impl Record {
    fn write(&self, w: &mut Writer) {
        match &self.status {
            Status::Pending => w.u8(0),
            Status::Committed if !self.writes.is_empty() => {
                w.u8(4);
                keys(w, &self.writes);
            }
            Status::Committed => w.u8(1),
            Status::Aborted => w.u8(2),
            Status::Staging(ks) => {
                w.u8(3);
                keys(w, ks);
            }
        }
        w.u64(self.ts.raw());
        w.u64(self.rank.raw());
        w.u64(self.heartbeat.raw());
    }

    fn read(r: &mut Reader<'_>) -> Option<Self> {
        let mut writes = Vec::new();
        let status = match r.u8()? {
            0 => Status::Pending,
            1 => Status::Committed,
            2 => Status::Aborted,
            3 => Status::Staging(read_keys(r)?),
            4 => {
                writes = read_keys(r)?;
                Status::Committed
            }
            _ => return None,
        };
        Some(Self {
            status,
            ts: Hybrid::from_raw(r.u64()?),
            rank: Hybrid::from_raw(r.u64()?),
            heartbeat: Hybrid::from_raw(r.u64()?),
            writes,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        self.write(&mut w);
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let rec = Self::read(&mut r)?;
        r.done().then_some(rec)
    }

    /// Ended: committed or aborted.
    pub fn ended(&self) -> bool {
        matches!(self.status, Status::Committed | Status::Aborted)
    }

    /// Nothing of it is asked for any more below `gone` ([`forgotten`]).
    /// (Rank 0: made before its range had a threshold, by who did not
    /// know its transaction's: it may be of any age.)
    fn past(&self, gone: Hybrid) -> bool {
        self.rank != Hybrid::ZERO && self.rank <= gone && self.ts <= gone
    }

    /// An answer to a stage refused ([`forgotten`]), not a record: its
    /// transaction is older than the history kept.
    pub fn too_old(&self) -> bool {
        self.status == Status::Aborted && self.ts == Hybrid::from_raw(u64::MAX)
    }

    /// Staging: committing in parallel (§M21 T6).
    pub fn staging(&self) -> bool {
        matches!(self.status, Status::Staging(_))
    }
}

fn corrupt(what: &str) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(format!("a range's {what} unreadable").into())
}

/// Key `k`'s intent, if it has one.
pub fn intent(t: &dyn KvTxn, k: &[u8]) -> Result<Option<Intent>> {
    t.get(&kind_key(k, INTENT))?
        .map(|v| Intent::decode(&v).ok_or_else(|| corrupt("intent")))
        .transpose()
}

/// Key `k`'s newest version at or below `ts`: its timestamp and value
/// (`None`: deleted then).
pub fn version_at(
    t: &dyn KvTxn,
    k: &[u8],
    ts: Hybrid,
) -> Result<Option<(Hybrid, Option<Vec<u8>>)>> {
    let from = version_key(k, ts);
    let to = kind_key(k, VERSION + 1);
    let mut it = t.scan(Bound::Included(&from), Bound::Excluded(&to))?;
    let Some(kv) = it.next() else {
        return Ok(None);
    };
    let (key, v) = kv?;
    let raw = u64::from_be_bytes(
        key[key.len() - 8..]
            .try_into()
            .map_err(|_| corrupt("version"))?,
    );
    let mut r = Reader::new(&v);
    let value = read_value(&mut r)
        .filter(|_| r.done())
        .ok_or_else(|| corrupt("version"))?;
    Ok(Some((Hybrid::from_raw(!raw), value)))
}

/// Key `k`'s newest version's timestamp.
pub fn newest(t: &dyn KvTxn, k: &[u8]) -> Result<Option<Hybrid>> {
    Ok(version_at(t, k, Hybrid::from_raw(u64::MAX))?.map(|v| v.0))
}

/// Key `k`'s read mark.
pub fn mark(t: &dyn KvTxn, k: &[u8]) -> Result<Mark> {
    match t.get(&kind_key(k, MARK))? {
        None => Ok(Mark::default()),
        Some(v) => {
            let mut r = Reader::new(&v);
            Mark::read(&mut r)
                .filter(|_| r.done())
                .ok_or_else(|| corrupt("read mark"))
        }
    }
}

fn raise_mark(t: &mut dyn KvTxn, k: &[u8], ts: Hybrid, txn: TxnId) -> Result<()> {
    let mut m = mark(t, k)?;
    if m.raise(ts, txn) {
        let mut w = Writer::default();
        m.write(&mut w);
        t.put(&kind_key(k, MARK), &w.0)?;
    }
    Ok(())
}

fn put_version(t: &mut dyn KvTxn, k: &[u8], ts: Hybrid, v: Option<&[u8]>) -> Result<()> {
    let mut w = Writer::default();
    value(&mut w, v);
    t.put(&version_key(k, ts), &w.0)
}

/// What a read of one key found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    /// The value as of the read's timestamp (`None`: none), and the
    /// version's timestamp (`None`: the reader's own intent, or nothing).
    Value(Option<Vec<u8>>, Option<Hybrid>),
    /// Another transaction's intent at or below the read's uncertainty
    /// limit: its outcome decides what the read sees.
    Locked(Intent),
    /// A version above the read's timestamp but within its uncertainty
    /// limit (§M21 T5): it may have been written before the read began,
    /// by a clock ahead — the read must move above it.
    Uncertain(Hybrid),
}

/// What key `k` holds for `txn` reading at `ts`, uncertain up to `limit`
/// (≥ `ts`); no mark left.
fn look(t: &dyn KvTxn, k: &[u8], ts: Hybrid, limit: Hybrid, txn: Option<TxnId>) -> Result<Read> {
    if let Some(i) = intent(t, k)? {
        if Some(i.txn) == txn {
            return Ok(Read::Value(i.value, None));
        }
        if i.ts <= limit {
            return Ok(Read::Locked(i));
        }
    }
    if limit > ts
        && let Some((at, _)) = version_at(t, k, limit)?
        && at > ts
    {
        return Ok(Read::Uncertain(at));
    }
    Ok(match version_at(t, k, ts)? {
        Some((at, v)) => Read::Value(v, Some(at)),
        None => Read::Value(None, None),
    })
}

/// Key `k` read at `ts` (uncertain up to `limit`) by transaction `txn`
/// (if it is one): its own intent's value, or the newest version at or
/// below `ts` — the key's mark raised to `ts` — unless another's intent
/// or an uncertain version is in the way.
pub fn read(
    t: &mut dyn KvTxn,
    k: &[u8],
    ts: Hybrid,
    limit: Hybrid,
    txn: Option<TxnId>,
) -> Result<Read> {
    let r = look(t, k, ts, limit.max(ts), txn)?;
    if let Read::Value(..) = &r {
        raise_mark(t, k, ts, txn.unwrap_or(0))?;
    }
    Ok(r)
}

/// What a scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scan {
    /// The keys and values there (deleted keys left out), in order; and
    /// the key to go on from (`None`: the span is done).
    Rows(Vec<Row>, Option<Vec<u8>>),
    /// Another's intent on this key.
    Locked(Vec<u8>, Intent),
    #[allow(missing_docs)]
    Uncertain(Hybrid),
}

/// Client keys `[start, end)` read at `ts` (uncertain up to `limit`) by
/// `txn`, at most `max` rows; the range's scan floor raised to `ts` (the
/// whole range's, a part read or all).
#[allow(clippy::too_many_arguments)]
pub fn scan(
    t: &mut dyn KvTxn,
    floor: &mut Mark,
    start: &[u8],
    end: Option<&[u8]>,
    ts: Hybrid,
    limit: Hybrid,
    txn: Option<TxnId>,
    max: u32,
) -> Result<Scan> {
    let limit = limit.max(ts);
    let (from, to) = span(start, end);
    let mut rows = Vec::new();
    let mut resume = None;
    // One pass over the span's entries in order (#39): each key's intent,
    // then its versions newest first, then its records and mark — read as
    // they come, what [`look`] would decide decided there.
    let mut entries = t.scan(Bound::Included(&from), Bound::Excluded(&to))?;
    let mut key: Option<KeyRead> = None;
    loop {
        let entry = entries.next().transpose()?;
        if let (Some(k), Some((stored, v))) = (&mut key, &entry)
            && stored.starts_with(&k.prefix)
        {
            k.take(stored, v, ts, limit, txn)?;
            continue;
        }
        if let Some(k) = key.take() {
            match k.read {
                Some(Read::Value(Some(v), _)) => rows.push((k.key, v)),
                Some(Read::Value(None, _)) | None => {}
                Some(Read::Locked(i)) => return Ok(Scan::Locked(k.key, i)),
                Some(Read::Uncertain(at)) => return Ok(Scan::Uncertain(at)),
            }
        }
        let Some((stored, v)) = entry else { break };
        let (client, prefix) = split_prefix(&stored).ok_or_else(|| corrupt("entry"))?;
        if rows.len() >= max.max(1) as usize {
            resume = Some(client);
            break;
        }
        let mut k = KeyRead {
            key: client,
            prefix: stored[..prefix].to_vec(),
            read: None,
        };
        k.take(&stored, &v, ts, limit, txn)?;
        key = Some(k);
    }
    floor.raise(ts, txn.unwrap_or(0));
    Ok(Scan::Rows(rows, resume))
}

/// A key's entries read in one pass ([`scan`]): what it reads as, once
/// decided.
struct KeyRead {
    key: Vec<u8>,
    /// Its entries' stored keys' common start (`00 25 · esc(k) · 00 01`).
    prefix: Vec<u8>,
    read: Option<Read>,
}

impl KeyRead {
    /// Entry `stored` (`v`) of the key taken, as [`look`] reads: its own
    /// intent's value; another's at or below `limit`, locked; the newest
    /// version at or below `limit`, uncertain if above `ts`, else the
    /// value.
    fn take(
        &mut self,
        stored: &[u8],
        v: &[u8],
        ts: Hybrid,
        limit: Hybrid,
        txn: Option<TxnId>,
    ) -> Result<()> {
        if self.read.is_some() {
            return Ok(());
        }
        let rest = &stored[self.prefix.len()..];
        match rest.first() {
            Some(&INTENT) => {
                let i = Intent::decode(v).ok_or_else(|| corrupt("intent"))?;
                if Some(i.txn) == txn {
                    self.read = Some(Read::Value(i.value, None));
                } else if i.ts <= limit {
                    self.read = Some(Read::Locked(i));
                }
            }
            Some(&VERSION) => {
                let raw = u64::from_be_bytes(
                    rest.get(1..9)
                        .and_then(|b| b.try_into().ok())
                        .ok_or_else(|| corrupt("version"))?,
                );
                let at = Hybrid::from_raw(!raw);
                if at > limit {
                    return Ok(());
                }
                if at > ts {
                    self.read = Some(Read::Uncertain(at));
                    return Ok(());
                }
                let mut r = Reader::new(v);
                let value = read_value(&mut r)
                    .filter(|_| r.done())
                    .ok_or_else(|| corrupt("version"))?;
                self.read = Some(Read::Value(value, Some(at)));
            }
            // Records anchored here, the key's mark.
            _ => {}
        }
        Ok(())
    }
}

/// [`split_key`], and where the key's entries' common start ends.
fn split_prefix(stored: &[u8]) -> Option<(Vec<u8>, usize)> {
    let rest = stored.strip_prefix(MVCC)?;
    let mut k = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        match (rest[i], rest.get(i + 1)) {
            (0, Some(0xff)) => {
                k.push(0);
                i += 2;
            }
            (0, Some(0x01)) => return Some((k, MVCC.len() + i + 2)),
            (0, _) => return None,
            (b, _) => {
                k.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Whether client keys `[start, end)` (`end` `None`: key `start` alone)
/// read at `from` by transaction `txn` would read the same at `to`: no
/// version in `(from, to]`, no other's intent at or below `to`.  If so,
/// the reads are marked at `to` (the key's mark, or the range's floor).
pub fn refresh(
    t: &mut dyn KvTxn,
    floor: &mut Mark,
    start: &[u8],
    end: Option<Option<&[u8]>>,
    from: Hybrid,
    to: Hybrid,
    txn: TxnId,
) -> Result<bool> {
    if !refreshes(t, start, end, from, to, txn)? {
        return Ok(false);
    }
    match end {
        None => raise_mark(t, start, to, txn)?,
        Some(_) => {
            floor.raise(to, txn);
        }
    }
    Ok(true)
}

/// [`refresh`]'s test, no mark left.
fn refreshes(
    t: &dyn KvTxn,
    start: &[u8],
    end: Option<Option<&[u8]>>,
    from: Hybrid,
    to: Hybrid,
    txn: TxnId,
) -> Result<bool> {
    let clean = |t: &dyn KvTxn, k: &[u8]| -> Result<bool> {
        if let Some(i) = intent(t, k)?
            && i.txn != txn
            && i.ts <= to
        {
            return Ok(false);
        }
        Ok(version_at(t, k, to)?.is_none_or(|(at, _)| at <= from))
    };
    let Some(end) = end else {
        return clean(t, start);
    };
    let (mut s, e) = span(start, end);
    while let Some(k) = next_key(t, &s, &e)? {
        if !clean(t, &k)? {
            return Ok(false);
        }
        s = after(&k);
    }
    Ok(true)
}

/// A read-only command — a read, reads, a scan or scans, a refresh —
/// answered as [`apply`] answers it, but from a node's lease rather than
/// its log (gh #37): nothing written, the marks it leaves given to
/// `mark` (a key's) and `floor` (the range's, for a span) instead;
/// `gone` the range's threshold.
/// `None`: not a read-only command.
pub fn evaluate_read(
    t: &mut dyn KvTxn,
    floor: &mut Mark,
    gone: Hybrid,
    op: &TxnOp,
    mark: &mut dyn FnMut(&[u8], Hybrid, TxnId),
) -> Result<Option<TxnOut>> {
    if !matches!(op, TxnOp::Write { .. } | TxnOp::OnePhase { .. })
        && let Some(out) = below(t, op, gone)?
    {
        return Ok(Some(out));
    }
    let mut one = |t: &dyn KvTxn, k: &[u8], ts: Hybrid, limit: Hybrid, txn: Option<TxnId>| {
        let r = look(t, k, ts, limit.max(ts), txn)?;
        if let Read::Value(..) = &r {
            mark(k, ts, txn.unwrap_or(0));
        }
        Ok::<_, nucleus_kv::Error>(r)
    };
    Ok(Some(match op {
        TxnOp::Read {
            key,
            ts,
            limit,
            txn,
        } => TxnOut::Read(one(t, key, *ts, *limit, *txn)?),
        TxnOp::Reads {
            keys,
            ts,
            limit,
            txn,
        } => TxnOut::Reads(
            keys.iter()
                .map(|k| one(t, k, *ts, *limit, *txn))
                .collect::<Result<_>>()?,
        ),
        // (A scan writes nothing but the floor it is given.)
        TxnOp::Scans {
            spans,
            ts,
            limit,
            txn,
            max,
        } => TxnOut::Scans(
            spans
                .iter()
                .map(|(a, b)| scan(t, floor, a, Some(b), *ts, *limit, *txn, *max))
                .collect::<Result<_>>()?,
        ),
        TxnOp::Scan {
            start,
            end,
            ts,
            limit,
            txn,
            max,
        } => TxnOut::Scanned(scan(
            t,
            floor,
            start,
            end.as_deref(),
            *ts,
            *limit,
            *txn,
            *max,
        )?),
        TxnOp::Refresh {
            start,
            end,
            from,
            to,
            txn,
        } => {
            let end = end.as_ref().map(|e| e.as_deref());
            let ok = refreshes(t, start, end, *from, *to, *txn)?;
            if ok {
                match end {
                    None => mark(start, *to, *txn),
                    Some(_) => {
                        floor.raise(*to, *txn);
                    }
                }
            }
            TxnOut::Refreshed(ok)
        }
        _ => return Ok(None),
    }))
}

/// What an intent's write came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// Written at this timestamp: the intent's, or pushed above reads.
    Done(Hybrid),
    /// Another transaction's intent is there.
    Locked(Intent),
    /// A version at or above the write's timestamp is there (a write
    /// committed since: CockroachDB's write-too-old).
    TooOld(Hybrid),
}

/// Where a write by `txn` at `ts` on `k` may go: above `k`'s mark and
/// the range's floor.
fn pushed(t: &dyn KvTxn, floor: &Mark, k: &[u8], ts: Hybrid, txn: TxnId) -> Result<Hybrid> {
    Ok(mark(t, k)?.push(ts, txn).max(floor.push(ts, txn)))
}

/// Intent `i` written on its key `k` (pushed above reads after it);
/// `over` counted up if a version is there to be written over.
pub fn write(
    t: &mut dyn KvTxn,
    floor: &Mark,
    over: &mut u64,
    k: &[u8],
    i: &Intent,
) -> Result<Written> {
    let old = intent(t, k)?;
    if let Some(o) = &old
        && o.txn != i.txn
    {
        return Ok(Written::Locked(o.clone()));
    }
    if let Some(at) = stands(old.as_ref(), i) {
        return Ok(Written::Done(at));
    }
    let newest = newest(t, k)?;
    if let Some(n) = newest
        && n >= i.ts
    {
        return Ok(Written::TooOld(n));
    }
    let mut at = pushed(t, floor, k, i.ts, i.txn)?;
    if let Some(o) = &old {
        at = at.max(o.ts);
    }
    let w = Intent {
        ts: at,
        ..i.clone()
    };
    t.put(&kind_key(k, INTENT), &w.encode())?;
    *over += u64::from(newest.is_some());
    Ok(Written::Done(at))
}

/// The timestamp `old` stands at, if it is `i` written already.
///
/// Its own intent there, the same value at or above this write's
/// timestamp: this write again — a call given up and asked elsewhere
/// while the first still ran (gh #41's forwards), or an earlier round's,
/// late — answered as the intent stands.  Moved above a read since, an
/// intent a staging record counts as written would leave the staged
/// timestamp after the commit was answered, and a recovery, finding it
/// missing, abort a transaction told committed (gh #47).
fn stands(old: Option<&Intent>, i: &Intent) -> Option<Hybrid> {
    old.filter(|o| o.txn == i.txn && i.ts <= o.ts && i.value == o.value)
        .map(|o| o.ts)
}

/// Whether intent `i`, written on `k` at its own timestamp, is answered
/// without being written: it stands already ([`stands`]), or a version at
/// or above it is there, or the range is collected up to there (`gone`).
/// So is every copy of a write that runs after its transaction's end: a
/// leader looks before it raises the timestamp, which would hide it.
pub fn answered(t: &dyn KvTxn, k: &[u8], i: &Intent, gone: Hybrid) -> Result<bool> {
    Ok(i.ts <= gone
        || stands(intent(t, k)?.as_ref(), i).is_some()
        || newest(t, k)?.is_some_and(|n| n >= i.ts))
}

/// What a transaction came to, for its intents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Committed at this timestamp.
    Commit(Hybrid),
    /// Aborted.
    Abort,
}

/// Transaction `txn`'s intent on `k`, if it is there, resolved: a
/// version at the commit's timestamp, or nothing.  Whether it was there.
pub fn resolve(t: &mut dyn KvTxn, k: &[u8], txn: TxnId, outcome: Outcome) -> Result<bool> {
    let Some(i) = intent(t, k)?.filter(|i| i.txn == txn) else {
        return Ok(false);
    };
    if let Outcome::Commit(ts) = outcome {
        put_version(t, k, ts.max(i.ts), i.value.as_deref())?;
    }
    t.delete(&kind_key(k, INTENT))?;
    Ok(true)
}

/// What a one-phase commit came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnePhase {
    /// Committed: every write a version at the timestamp.
    Done,
    /// Not committed: another's intent on this key is in the way.
    Locked(Vec<u8>, Intent),
    /// Not committed: a version at or above the timestamp.
    TooOld(Hybrid),
    /// Not committed: a read at or after the timestamp — the commit
    /// must move here (its reads refreshed first).
    Pushed(Hybrid),
}

/// Transaction `txn`'s writes, all on this range, committed at `ts` in
/// one step if nothing is in the way (§M21 T3: no intent, no record) —
/// pushed, not committed, if `above` is past `ts`; `over` counted up by
/// the versions written over.
pub fn one_phase(
    t: &mut dyn KvTxn,
    floor: &Mark,
    over: &mut u64,
    txn: TxnId,
    ts: Hybrid,
    writes: &[Put],
    above: Hybrid,
) -> Result<OnePhase> {
    let mut push = ts.max(above);
    let mut had = 0;
    for (k, _) in writes {
        if let Some(i) = intent(t, k)?
            && i.txn != txn
        {
            return Ok(OnePhase::Locked(k.clone(), i));
        }
        if let Some(n) = newest(t, k)? {
            if n >= ts {
                return Ok(OnePhase::TooOld(n));
            }
            had += 1;
        }
        push = push.max(pushed(t, floor, k, ts, txn)?);
    }
    if push > ts {
        return Ok(OnePhase::Pushed(push));
    }
    for (k, v) in writes {
        put_version(t, k, ts, v.as_deref())?;
        if intent(t, k)?.is_some() {
            // Its own, from before: gone.
            t.delete(&kind_key(k, INTENT))?;
        }
    }
    *over += had;
    Ok(OnePhase::Done)
}

/// The answer of `op` where it asks for what a range collected up to
/// `gone` no longer tells: a read below it is told to move there, as from
/// an uncertain version, a refresh from below that it changed, a write at
/// or below it that it is too old — the answers these commands have
/// already, so whoever asks does what is right, of whatever release.
/// `None`: nothing of it is below.
fn below(t: &dyn KvTxn, op: &TxnOp, gone: Hybrid) -> Result<Option<TxnOut>> {
    if gone == Hybrid::ZERO {
        return Ok(None);
    }
    Ok(match op {
        TxnOp::Read { ts, .. } if *ts < gone => Some(TxnOut::Read(Read::Uncertain(gone))),
        TxnOp::Reads { ts, keys, .. } if *ts < gone => {
            Some(TxnOut::Reads(vec![Read::Uncertain(gone); keys.len()]))
        }
        TxnOp::Scan { ts, .. } if *ts < gone => Some(TxnOut::Scanned(Scan::Uncertain(gone))),
        TxnOp::Scans { ts, spans, .. } if *ts < gone => {
            Some(TxnOut::Scans(vec![Scan::Uncertain(gone); spans.len()]))
        }
        TxnOp::Refresh { from, .. } if *from < gone => Some(TxnOut::Refreshed(false)),
        // (Its intent there already stands, whatever was collected since.)
        TxnOp::Write { key, intent: i }
            if i.ts <= gone && stands(intent(t, key)?.as_ref(), i).is_none() =>
        {
            Some(TxnOut::Written(Written::TooOld(gone)))
        }
        TxnOp::OnePhase { ts, .. } if *ts <= gone => Some(TxnOut::OnePhase(OnePhase::TooOld(gone))),
        _ => None,
    })
}

/// Of `keys`, the versions no read at or above `gone` sees removed, at
/// most `most` of them, and the read marks at or below it (no write goes
/// there any more).  How many entries went, and whether some were left.
fn collect(t: &mut dyn KvTxn, keys: &[Vec<u8>], gone: Hybrid, most: u32) -> Result<(u32, bool)> {
    let (mut removed, mut left) = (0u32, false);
    for k in keys {
        let from = version_key(k, gone);
        let to = kind_key(k, VERSION + 1);
        // The newest at or below `gone`, what it holds, and those older,
        // as many as may still go.
        let (newest, older) = {
            let mut it = t.scan(Bound::Included(&from), Bound::Excluded(&to))?;
            let newest = it.next().transpose()?;
            let room = most.saturating_sub(removed) as usize;
            let older: Vec<Vec<u8>> = it
                .take(room.saturating_add(1))
                .map(|e| e.map(|e| e.0))
                .collect::<Result<_>>()?;
            (newest, older)
        };
        let room = most.saturating_sub(removed) as usize;
        let more = older.len() > room;
        for old in older.iter().take(room) {
            t.delete(old)?;
            removed += 1;
        }
        if more {
            left = true;
            continue;
        }
        // A deletion with nothing under it any more says nothing: gone
        // too — only then: an older version left would be read again.
        if let Some((at, v)) = newest {
            let mut r = Reader::new(&v);
            if read_value(&mut r)
                .ok_or_else(|| corrupt("version"))?
                .is_none()
            {
                t.delete(&at)?;
                removed += 1;
            }
        }
        let m = mark(t, k)?;
        if m != Mark::default() && m.ts <= gone {
            t.delete(&kind_key(k, MARK))?;
            removed += 1;
        }
    }
    Ok((removed, left))
}

/// Of `records`, those of transactions ended and past `gone` removed: how
/// many.  Whether a committed one's intents are resolved, the sender knows.
fn collect_records(t: &mut dyn KvTxn, records: &[(Vec<u8>, TxnId)], gone: Hybrid) -> Result<u32> {
    let mut removed = 0;
    for (anchor, txn) in records {
        if record(t, anchor, *txn)?.is_some_and(|r| r.ended() && r.past(gone)) {
            t.delete(&record_key(anchor, *txn))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// What a look for keys to collect found ([`garbage`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Garbage {
    /// Keys with something [`TxnOp::Collect`] would remove.
    pub keys: Vec<Vec<u8>>,
    /// Records of transactions past the threshold, with their anchors:
    /// to settle first ([`crate::txn::settle`]).
    pub records: Vec<(Vec<u8>, TxnId, Record)>,
    /// The keys met that stay.
    pub kept: u64,
    /// Where to look on (`None`: the span is done).
    pub next: Option<Vec<u8>>,
}

/// Keys of `[start, end)` holding what collecting up to `gone` removes,
/// `most` at most, some `entries` stored entries looked at: a pass over a
/// store's snapshot, by a range's leader before it proposes
/// [`TxnOp::Collect`] — what the command removes, its apply decides anew.
pub fn garbage(
    t: &dyn KvTxn,
    start: &[u8],
    end: Option<&[u8]>,
    gone: Hybrid,
    most: usize,
    entries: usize,
) -> Result<Garbage> {
    let (mut from, to) = span(start, end);
    let mut out = Garbage::default();
    let mut looked = 0;
    // The key being read, its entries' common start, what they say.
    let mut key: Option<(Vec<u8>, Vec<u8>, Look)> = None;
    'seek: loop {
        let mut it = t.scan(Bound::Included(&from), Bound::Excluded(&to))?;
        loop {
            let entry = it.next().transpose()?;
            if let (Some((_, prefix, l)), Some((stored, v))) = (&mut key, &entry)
                && stored.starts_with(prefix)
            {
                looked += 1;
                l.take(&stored[prefix.len()..], v, gone)?;
            } else {
                if let Some((k, _, l)) = key.take() {
                    if l.mark && !l.stays {
                        out.keys.push(k);
                    } else {
                        out.kept += 1;
                    }
                }
                let Some((stored, v)) = entry else {
                    return Ok(out);
                };
                let (client, n) = split_prefix(&stored).ok_or_else(|| corrupt("entry"))?;
                if out.keys.len() >= most || looked >= entries {
                    out.next = Some(client);
                    return Ok(out);
                }
                looked += 1;
                let mut l = Look::default();
                l.take(&stored[n..], &v, gone)?;
                key = Some((client, stored[..n].to_vec(), l));
            }
            let Some((k, _, l)) = &mut key else { continue };
            if let Some((txn, r)) = l.record.take() {
                if out.records.len() >= most {
                    // The rest of a key's with the next look.
                    out.next = Some(k.clone());
                    return Ok(out);
                }
                out.records.push((k.clone(), txn, r));
            }
            if l.goes && !l.listed {
                // Its other versions skipped, however many.
                l.listed = true;
                out.keys.push(k.clone());
                from = kind_key(k, RECORD);
                continue 'seek;
            }
        }
    }
}

/// What a key's entries say so far ([`garbage`]).
#[derive(Default)]
struct Look {
    /// Versions at or below the threshold met.
    old: u32,
    /// One of them goes: a second, or a newest that is a deletion.
    goes: bool,
    /// Something of the key stays.
    stays: bool,
    /// The key is among those found already.
    listed: bool,
    /// Its read mark may go (with the key: a mark alone, left by a read
    /// of a key not there, or deleted and collected).
    mark: bool,
    /// The record just met, if it may go.
    record: Option<(TxnId, Record)>,
}

impl Look {
    /// One entry (`rest`: its stored key from its kind on).
    fn take(&mut self, rest: &[u8], v: &[u8], gone: Hybrid) -> Result<()> {
        match rest.first() {
            Some(&VERSION) => {
                self.stays = true;
                let raw = rest
                    .get(1..9)
                    .and_then(|b| b.try_into().ok())
                    .map(u64::from_be_bytes)
                    .ok_or_else(|| corrupt("version"))?;
                if Hybrid::from_raw(!raw) <= gone {
                    self.old += 1;
                    let deletion = read_value(&mut Reader::new(v))
                        .ok_or_else(|| corrupt("version"))?
                        .is_none();
                    self.goes = self.old > 1 || deletion;
                }
            }
            Some(&MARK) => {
                let m = Mark::read(&mut Reader::new(v)).ok_or_else(|| corrupt("read mark"))?;
                self.mark = m.ts <= gone;
                self.stays |= !self.mark;
            }
            Some(&RECORD) => {
                self.stays = true;
                let txn = rest
                    .get(1..)
                    .and_then(|b| b.try_into().ok())
                    .map(TxnId::from_be_bytes)
                    .ok_or_else(|| corrupt("transaction record"))?;
                let r = Record::decode(v).ok_or_else(|| corrupt("transaction record"))?;
                // (A committed one whose writes are not known stays.)
                if r.past(gone) && (r.status != Status::Committed || !r.writes.is_empty()) {
                    self.record = Some((txn, r));
                }
            }
            // An intent.
            _ => self.stays = true,
        }
        Ok(())
    }
}

/// Transaction `txn`'s record beside `anchor`.
pub fn record(t: &dyn KvTxn, anchor: &[u8], txn: TxnId) -> Result<Option<Record>> {
    t.get(&record_key(anchor, txn))?
        .map(|v| Record::decode(&v).ok_or_else(|| corrupt("transaction record")))
        .transpose()
}

/// Transaction `txn`'s record beside `anchor` set to `r`.
pub fn set_record(t: &mut dyn KvTxn, anchor: &[u8], txn: TxnId, r: &Record) -> Result<()> {
    t.put(&record_key(anchor, txn), &r.encode())
}

/// Every entry of client keys `[start, end)`: as a snapshot carries them.
pub fn entries(t: &dyn KvTxn, start: &[u8], end: Option<&[u8]>) -> Result<Vec<Row>> {
    let (s, e) = span(start, end);
    t.scan(Bound::Included(&s), Bound::Excluded(&e))?.collect()
}

/// The client key an entry's stored key is of (`None`: not an entry).
pub fn key_of(stored: &[u8]) -> Option<Vec<u8>> {
    split_key(stored)
}

/// A change to a transaction's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOp {
    /// Made pending, ranked `ts`, if it is not there (else left as it is).
    Begin {
        #[allow(missing_docs)]
        ts: Hybrid,
        /// The coordinator's clock now.
        now: Hybrid,
    },
    /// Its coordinator alive at `now` (an open record only).
    Heartbeat {
        #[allow(missing_docs)]
        now: Hybrid,
    },
    /// Staged (§M21 T6): to commit at `ts` once each of `writes` holds its
    /// intent at or below it — a pending record, none (made, ranked
    /// `rank`), or one staged lower (staged again higher); alive at
    /// `now`.
    Stage {
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        rank: Hybrid,
        #[allow(missing_docs)]
        now: Hybrid,
        #[allow(missing_docs)]
        writes: Vec<Vec<u8>>,
    },
    /// A staging record's outcome as its recovery found it (§M21 T6):
    /// committed (every write's intent there at or below its timestamp)
    /// or aborted (one never can be) — if it is still staged at `ts`
    /// (else left as it is: staged again, or ended).
    Recover {
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        commit: bool,
    },
    /// Ended: committed or aborted (an open record, or none — an abort
    /// of one never begun leaves an aborted record, so a late begin finds
    /// it).  An ended record is left as it is.
    End {
        #[allow(missing_docs)]
        outcome: Outcome,
    },
    /// Pushed by transaction `pusher`, ranked `pusher_ts`, at `now`: a
    /// pending record aborted if younger than the pusher (wound-wait: the
    /// older wounds the younger) or silent past `expiry` microseconds
    /// (abandoned); none, aborted if the intent met (written at `since`)
    /// is older than `expiry` — its record may still be on its way (a
    /// parallel commit's).  A staging record is never aborted here: it
    /// may have committed already — the pusher recovers it.
    Push {
        #[allow(missing_docs)]
        pusher: TxnId,
        #[allow(missing_docs)]
        pusher_ts: Hybrid,
        #[allow(missing_docs)]
        now: Hybrid,
        #[allow(missing_docs)]
        expiry: u64,
        #[allow(missing_docs)]
        since: Hybrid,
    },
    /// Read only.
    Get,
    /// Read only, its answer held by the range's leader until the
    /// record's status is no longer `seen` ([`status_of`]) or `max` µs
    /// passed (gh #36: a waiter told the moment the transaction it waits
    /// on ends, not polling with pushes and sleeps — CockroachDB's wait
    /// queue at the record's leaseholder).  Applied, a get.
    Watch {
        #[allow(missing_docs)]
        seen: u8,
        #[allow(missing_docs)]
        max: u64,
    },
}

/// A watch's `seen` no status has: answered at once, the record as it is.
pub const ANY_STATUS: u8 = u8::MAX;

/// A record's status as [`RecordOp::Watch`] compares it: 0 none, 1
/// pending, 2 staging, 3 committed, 4 aborted.
pub fn status_of(r: Option<&Record>) -> u8 {
    match r.map(|r| &r.status) {
        None => 0,
        Some(Status::Pending) => 1,
        Some(Status::Staging(_)) => 2,
        Some(Status::Committed) => 3,
        Some(Status::Aborted) => 4,
    }
}

/// A transactional command on a range (PLAN.md §M21): on one key or a
/// span of them, or on a transaction's record beside its anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOp {
    /// Intent written ([`write`]).
    Write {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        intent: Intent,
    },
    /// Key read at `ts`, uncertain up to `limit`, by `txn` ([`read`]).
    Read {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        limit: Hybrid,
        #[allow(missing_docs)]
        txn: Option<TxnId>,
    },
    /// Keys of one range read at `ts`, uncertain up to `limit`, by `txn`
    /// — each as [`TxnOp::Read`] reads it, in one command (§M22 Q3: a
    /// lookup join's keys, a range's at once).
    Reads {
        #[allow(missing_docs)]
        keys: Vec<Vec<u8>>,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        limit: Hybrid,
        #[allow(missing_docs)]
        txn: Option<TxnId>,
    },
    /// Spans `[start, end)` of one range read at `ts`, uncertain up to
    /// `limit`, by `txn` — each as [`TxnOp::Scan`] reads it, at most `max`
    /// rows a span, in one command (§M22: a lookup join's key prefixes, a
    /// range's at once).  The spans are in key order.
    Scans {
        #[allow(missing_docs)]
        spans: Vec<(Vec<u8>, Vec<u8>)>,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        limit: Hybrid,
        #[allow(missing_docs)]
        txn: Option<TxnId>,
        #[allow(missing_docs)]
        max: u32,
    },
    /// Keys `[start, end)` read ([`scan`]); `end` within the range.
    Scan {
        #[allow(missing_docs)]
        start: Vec<u8>,
        #[allow(missing_docs)]
        end: Option<Vec<u8>>,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        limit: Hybrid,
        #[allow(missing_docs)]
        txn: Option<TxnId>,
        #[allow(missing_docs)]
        max: u32,
    },
    /// Reads refreshed from `from` to `to` ([`refresh`]): key `start`
    /// (`end` `None`), or `[start, end)`.
    Refresh {
        #[allow(missing_docs)]
        start: Vec<u8>,
        #[allow(missing_docs)]
        end: Option<Option<Vec<u8>>>,
        #[allow(missing_docs)]
        from: Hybrid,
        #[allow(missing_docs)]
        to: Hybrid,
        #[allow(missing_docs)]
        txn: TxnId,
    },
    /// `txn`'s intent on `key` resolved ([`resolve`]).
    Resolve {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        txn: TxnId,
        #[allow(missing_docs)]
        outcome: Outcome,
    },
    /// `txn`'s writes committed at once ([`one_phase`]); keys of one
    /// range.
    OnePhase {
        #[allow(missing_docs)]
        txn: TxnId,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        writes: Vec<Put>,
        /// Not committed below this (a lease's read marks, met by the
        /// leader before it proposed the command, gh #37): pushed here
        /// instead — the answer the log gives, so a client's command sent
        /// twice is answered one way.  `Hybrid::ZERO`: none.
        above: Hybrid,
    },
    /// Whether `txn`'s intent is on `key` at or below `ts` (a staging
    /// record's recovery, §M21 T6); if not, and `prevent`, the key marked
    /// read at `ts` by `by`, so it never will be — a late write of it is
    /// pushed above.  (Not `prevent`: a look only, changing nothing — a
    /// pusher's before the record expires, gh #41.)
    Query {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        txn: TxnId,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        by: TxnId,
        #[allow(missing_docs)]
        prevent: bool,
    },
    /// `txn`'s record beside `anchor` changed.
    Record {
        #[allow(missing_docs)]
        anchor: Vec<u8>,
        #[allow(missing_docs)]
        txn: TxnId,
        #[allow(missing_docs)]
        op: RecordOp,
    },
    /// The range holding `start` collected up to `threshold`: of `keys`,
    /// what no read at or above it sees removed, `most` entries at most
    /// (so an apply stays short).  Proposed only from the cluster's level
    /// of [`nucleus_storage::compat::COLLECT`]: a release before cannot
    /// read it.
    Collect {
        /// The range's start.
        start: Vec<u8>,
        #[allow(missing_docs)]
        threshold: Hybrid,
        /// The keys, as [`garbage`] found them; the apply looks anew.
        keys: Vec<Vec<u8>>,
        #[allow(missing_docs)]
        most: u32,
        /// Records to remove, by their anchors: of transactions ended, no
        /// intent of a committed one left ([`crate::txn::settle`]).
        records: Vec<(Vec<u8>, TxnId)>,
    },
}

/// A [`TxnOp`]'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOut {
    #[allow(missing_docs)]
    Written(Written),
    #[allow(missing_docs)]
    Read(Read),
    /// [`TxnOp::Reads`]'s: a read a key, in its order.
    Reads(Vec<Read>),
    #[allow(missing_docs)]
    Scanned(Scan),
    /// [`TxnOp::Scans`]'s: a span's scan, in its order.
    Scans(Vec<Scan>),
    /// Whether the reads were the same.
    Refreshed(bool),
    /// Whether the intent was there.
    Resolved(bool),
    #[allow(missing_docs)]
    OnePhase(OnePhase),
    /// The record as it is after the change (`None`: none).
    Record(Option<Record>),
    /// Whether the intent queried was there.
    Found(bool),
    /// The entries a collection removed, and whether it left some of its
    /// keys' for another.
    Collected(u32, bool),
}

fn outcome(w: &mut Writer, o: Outcome) {
    match o {
        Outcome::Commit(ts) => {
            w.u8(1);
            w.u64(ts.raw());
        }
        Outcome::Abort => w.u8(2),
    }
}

fn read_outcome(r: &mut Reader<'_>) -> Option<Outcome> {
    match r.u8()? {
        1 => Some(Outcome::Commit(Hybrid::from_raw(r.u64()?))),
        2 => Some(Outcome::Abort),
        _ => None,
    }
}

fn txn_opt(w: &mut Writer, t: Option<TxnId>) {
    match t {
        None => w.u8(0),
        Some(t) => {
            w.u8(1);
            id(w, t);
        }
    }
}

fn read_txn_opt(r: &mut Reader<'_>) -> Option<Option<TxnId>> {
    match r.u8()? {
        0 => Some(None),
        1 => Some(Some(read_id(r)?)),
        _ => None,
    }
}

fn read_bool(r: &mut Reader<'_>) -> Option<bool> {
    match r.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn ts(r: &mut Reader<'_>) -> Option<Hybrid> {
    Some(Hybrid::from_raw(r.u64()?))
}

impl TxnOp {
    /// The key it is on: the anchor, for a record's; the first, for a
    /// span's or a one-phase commit's.
    pub fn key(&self) -> &[u8] {
        match self {
            TxnOp::Write { key, .. }
            | TxnOp::Read { key, .. }
            | TxnOp::Resolve { key, .. }
            | TxnOp::Query { key, .. } => key,
            TxnOp::Scan { start, .. }
            | TxnOp::Refresh { start, .. }
            | TxnOp::Collect { start, .. } => start,
            TxnOp::OnePhase { writes, .. } => writes.first().map_or(&[][..], |w| &w.0),
            TxnOp::Reads { keys, .. } => keys.first().map_or(&[][..], Vec::as_slice),
            TxnOp::Scans { spans, .. } => spans.first().map_or(&[][..], |s| &s.0),
            TxnOp::Record { anchor, .. } => anchor,
        }
    }

    /// Every single key it is on (a span's first; its end apart).
    pub fn keys(&self) -> Vec<&[u8]> {
        match self {
            TxnOp::OnePhase { writes, .. } => writes.iter().map(|w| w.0.as_slice()).collect(),
            TxnOp::Reads { keys, .. } => keys.iter().map(Vec::as_slice).collect(),
            TxnOp::Collect {
                start,
                keys,
                records,
                ..
            } => std::iter::once(start)
                .chain(keys)
                .chain(records.iter().map(|r| &r.0))
                .map(Vec::as_slice)
                .collect(),
            TxnOp::Scans { spans, .. } => spans.iter().map(|s| s.0.as_slice()).collect(),
            _ => vec![self.key()],
        }
    }

    /// A span's end, if it is a span's (`Some(None)`: to the last key).
    pub fn end(&self) -> Option<Option<&[u8]>> {
        match self {
            TxnOp::Scan { end, .. } | TxnOp::Refresh { end: Some(end), .. } => Some(end.as_deref()),
            // The farthest of its spans' ends.
            TxnOp::Scans { spans, .. } => spans.iter().map(|s| s.1.as_slice()).max().map(Some),
            _ => None,
        }
    }

    /// As bytes (a command forwarded between servers).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::default();
        self.encode(&mut w);
        w.0
    }

    /// From [`TxnOp::to_bytes`]'s.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let mut r = Reader::new(b);
        let op = Self::decode(&mut r)?;
        r.done().then_some(op)
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            TxnOp::Collect {
                start,
                threshold,
                keys: ks,
                most,
                records,
            } => {
                w.u8(13);
                w.bytes(start);
                w.u64(threshold.raw());
                keys(w, ks);
                w.u32(*most);
                w.u32(u32::try_from(records.len()).expect("fewer"));
                for (anchor, txn) in records {
                    w.bytes(anchor);
                    id(w, *txn);
                }
            }
            TxnOp::Write { key, intent } => {
                w.u8(1);
                w.bytes(key);
                intent.write(w);
            }
            TxnOp::Read {
                key,
                ts,
                limit,
                txn,
            } => {
                w.u8(2);
                w.bytes(key);
                w.u64(ts.raw());
                w.u64(limit.raw());
                txn_opt(w, *txn);
            }
            TxnOp::Reads {
                keys,
                ts,
                limit,
                txn,
            } => {
                w.u8(9);
                w.u32(keys.len() as u32);
                for k in keys {
                    w.bytes(k);
                }
                w.u64(ts.raw());
                w.u64(limit.raw());
                txn_opt(w, *txn);
            }
            TxnOp::Resolve {
                key,
                txn,
                outcome: o,
            } => {
                w.u8(3);
                w.bytes(key);
                id(w, *txn);
                outcome(w, *o);
            }
            TxnOp::Record { anchor, txn, op } => {
                w.u8(4);
                w.bytes(anchor);
                id(w, *txn);
                match op {
                    RecordOp::Begin { ts, now } => {
                        w.u8(1);
                        w.u64(ts.raw());
                        w.u64(now.raw());
                    }
                    RecordOp::Heartbeat { now } => {
                        w.u8(2);
                        w.u64(now.raw());
                    }
                    RecordOp::End { outcome: o } => {
                        w.u8(3);
                        outcome(w, *o);
                    }
                    RecordOp::Get => w.u8(4),
                    RecordOp::Stage {
                        ts,
                        rank,
                        now,
                        writes,
                    } => {
                        w.u8(5);
                        w.u64(ts.raw());
                        w.u64(rank.raw());
                        w.u64(now.raw());
                        keys(w, writes);
                    }
                    RecordOp::Push {
                        pusher,
                        pusher_ts,
                        now,
                        expiry,
                        since,
                    } => {
                        w.u8(6);
                        id(w, *pusher);
                        w.u64(pusher_ts.raw());
                        w.u64(now.raw());
                        w.u64(*expiry);
                        w.u64(since.raw());
                    }
                    RecordOp::Recover { ts, commit } => {
                        w.u8(7);
                        w.u64(ts.raw());
                        w.u8(u8::from(*commit));
                    }
                    RecordOp::Watch { seen, max } => {
                        w.u8(8);
                        w.u8(*seen);
                        w.u64(*max);
                    }
                }
            }
            TxnOp::Scans {
                spans,
                ts,
                limit,
                txn,
                max,
            } => {
                w.u8(10);
                w.u32(spans.len() as u32);
                for (a, b) in spans {
                    w.bytes(a);
                    w.bytes(b);
                }
                w.u64(ts.raw());
                w.u64(limit.raw());
                txn_opt(w, *txn);
                w.u32(*max);
            }
            TxnOp::Scan {
                start,
                end,
                ts,
                limit,
                txn,
                max,
            } => {
                w.u8(5);
                w.bytes(start);
                value(w, end.as_deref());
                w.u64(ts.raw());
                w.u64(limit.raw());
                txn_opt(w, *txn);
                w.u32(*max);
            }
            TxnOp::Refresh {
                start,
                end,
                from,
                to,
                txn,
            } => {
                w.u8(6);
                w.bytes(start);
                match end {
                    None => w.u8(0),
                    Some(e) => {
                        w.u8(1);
                        value(w, e.as_deref());
                    }
                }
                w.u64(from.raw());
                w.u64(to.raw());
                id(w, *txn);
            }
            TxnOp::Query {
                key,
                txn,
                ts,
                by,
                prevent,
            } => {
                w.u8(if *prevent { 8 } else { 12 });
                w.bytes(key);
                id(w, *txn);
                w.u64(ts.raw());
                id(w, *by);
            }
            TxnOp::OnePhase {
                txn,
                ts,
                writes,
                above,
            } => {
                // (11: with a floor; 7, as before it had one, without.)
                w.u8(if *above == Hybrid::ZERO { 7 } else { 11 });
                id(w, *txn);
                w.u64(ts.raw());
                w.u32(u32::try_from(writes.len()).expect("fewer"));
                for (k, v) in writes {
                    w.bytes(k);
                    value(w, v.as_deref());
                }
                if *above != Hybrid::ZERO {
                    w.u64(above.raw());
                }
            }
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Option<Self> {
        Some(match r.u8()? {
            1 => TxnOp::Write {
                key: r.bytes()?.to_vec(),
                intent: Intent::read(r)?,
            },
            2 => TxnOp::Read {
                key: r.bytes()?.to_vec(),
                ts: ts(r)?,
                limit: ts(r)?,
                txn: read_txn_opt(r)?,
            },
            9 => {
                let n = r.u32()?;
                let keys = (0..n)
                    .map(|_| Some(r.bytes()?.to_vec()))
                    .collect::<Option<Vec<_>>>()?;
                TxnOp::Reads {
                    keys,
                    ts: ts(r)?,
                    limit: ts(r)?,
                    txn: read_txn_opt(r)?,
                }
            }
            10 => {
                let n = r.u32()?;
                let spans = (0..n)
                    .map(|_| Some((r.bytes()?.to_vec(), r.bytes()?.to_vec())))
                    .collect::<Option<Vec<_>>>()?;
                TxnOp::Scans {
                    spans,
                    ts: ts(r)?,
                    limit: ts(r)?,
                    txn: read_txn_opt(r)?,
                    max: r.u32()?,
                }
            }
            3 => TxnOp::Resolve {
                key: r.bytes()?.to_vec(),
                txn: read_id(r)?,
                outcome: read_outcome(r)?,
            },
            4 => TxnOp::Record {
                anchor: r.bytes()?.to_vec(),
                txn: read_id(r)?,
                op: match r.u8()? {
                    1 => RecordOp::Begin {
                        ts: ts(r)?,
                        now: ts(r)?,
                    },
                    2 => RecordOp::Heartbeat { now: ts(r)? },
                    3 => RecordOp::End {
                        outcome: read_outcome(r)?,
                    },
                    4 => RecordOp::Get,
                    5 => RecordOp::Stage {
                        ts: ts(r)?,
                        rank: ts(r)?,
                        now: ts(r)?,
                        writes: read_keys(r)?,
                    },
                    6 => RecordOp::Push {
                        pusher: read_id(r)?,
                        pusher_ts: ts(r)?,
                        now: ts(r)?,
                        expiry: r.u64()?,
                        since: ts(r)?,
                    },
                    7 => RecordOp::Recover {
                        ts: ts(r)?,
                        commit: read_bool(r)?,
                    },
                    8 => RecordOp::Watch {
                        seen: r.u8()?,
                        max: r.u64()?,
                    },
                    _ => return None,
                },
            },
            5 => TxnOp::Scan {
                start: r.bytes()?.to_vec(),
                end: read_value(r)?,
                ts: ts(r)?,
                limit: ts(r)?,
                txn: read_txn_opt(r)?,
                max: r.u32()?,
            },
            6 => TxnOp::Refresh {
                start: r.bytes()?.to_vec(),
                end: match r.u8()? {
                    0 => None,
                    1 => Some(read_value(r)?),
                    _ => return None,
                },
                from: ts(r)?,
                to: ts(r)?,
                txn: read_id(r)?,
            },
            tag @ (7 | 11) => TxnOp::OnePhase {
                txn: read_id(r)?,
                ts: ts(r)?,
                writes: (0..r.u32()?)
                    .map(|_| Some((r.bytes()?.to_vec(), read_value(r)?)))
                    .collect::<Option<_>>()?,
                above: if tag == 11 { ts(r)? } else { Hybrid::ZERO },
            },
            tag @ (8 | 12) => TxnOp::Query {
                key: r.bytes()?.to_vec(),
                txn: read_id(r)?,
                ts: ts(r)?,
                by: read_id(r)?,
                prevent: tag == 8,
            },
            13 => TxnOp::Collect {
                start: r.bytes()?.to_vec(),
                threshold: ts(r)?,
                keys: read_keys(r)?,
                most: r.u32()?,
                records: {
                    let n = r.u32()?;
                    (0..n)
                        .map(|_| Some((r.bytes()?.to_vec(), read_id(r)?)))
                        .collect::<Option<_>>()?
                },
            },
            _ => return None,
        })
    }
}

fn read_out(w: &mut Writer, x: &Read) {
    match x {
        Read::Value(v, at) => {
            w.u8(0);
            value(w, v.as_deref());
            // (A version's timestamp is never 0.)
            w.u64(at.map_or(0, Hybrid::raw));
        }
        Read::Locked(i) => {
            w.u8(1);
            i.write(w);
        }
        Read::Uncertain(at) => {
            w.u8(2);
            w.u64(at.raw());
        }
    }
}

fn scan_out(w: &mut Writer, s: &Scan) {
    match s {
        Scan::Rows(rows, resume) => {
            w.u8(0);
            w.u32(u32::try_from(rows.len()).expect("fewer"));
            for (k, v) in rows {
                w.bytes(k);
                w.bytes(v);
            }
            value(w, resume.as_deref());
        }
        Scan::Locked(k, i) => {
            w.u8(1);
            w.bytes(k);
            i.write(w);
        }
        Scan::Uncertain(at) => {
            w.u8(2);
            w.u64(at.raw());
        }
    }
}

fn read_scan_out(r: &mut Reader<'_>) -> Option<Scan> {
    Some(match r.u8()? {
        0 => {
            let rows = (0..r.u32()?)
                .map(|_| Some((r.bytes()?.to_vec(), r.bytes()?.to_vec())))
                .collect::<Option<Vec<_>>>()?;
            Scan::Rows(rows, read_value(r)?)
        }
        1 => Scan::Locked(r.bytes()?.to_vec(), Intent::read(r)?),
        2 => Scan::Uncertain(ts(r)?),
        _ => return None,
    })
}

fn read_read_out(r: &mut Reader<'_>) -> Option<Read> {
    Some(match r.u8()? {
        0 => {
            let v = read_value(r)?;
            let at = r.u64()?;
            Read::Value(v, (at != 0).then(|| Hybrid::from_raw(at)))
        }
        1 => Read::Locked(Intent::read(r)?),
        2 => Read::Uncertain(ts(r)?),
        _ => return None,
    })
}

impl TxnOut {
    /// As a command's result's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            TxnOut::Written(x) => {
                w.u8(1);
                match x {
                    Written::Done(at) => {
                        w.u8(0);
                        w.u64(at.raw());
                    }
                    Written::Locked(i) => {
                        w.u8(1);
                        i.write(&mut w);
                    }
                    Written::TooOld(ts) => {
                        w.u8(2);
                        w.u64(ts.raw());
                    }
                }
            }
            TxnOut::Read(x) => {
                w.u8(2);
                read_out(&mut w, x);
            }
            TxnOut::Reads(xs) => {
                w.u8(9);
                w.u32(xs.len() as u32);
                for x in xs {
                    read_out(&mut w, x);
                }
            }
            TxnOut::Resolved(b) => {
                w.u8(3);
                w.u8(u8::from(*b));
            }
            TxnOut::Record(rec) => {
                w.u8(4);
                match rec {
                    None => w.u8(0),
                    Some(rec) => {
                        w.u8(1);
                        rec.write(&mut w);
                    }
                }
            }
            TxnOut::Scanned(x) => {
                w.u8(5);
                scan_out(&mut w, x);
            }
            TxnOut::Scans(xs) => {
                w.u8(10);
                w.u32(xs.len() as u32);
                for x in xs {
                    scan_out(&mut w, x);
                }
            }
            TxnOut::Refreshed(b) => {
                w.u8(6);
                w.u8(u8::from(*b));
            }
            TxnOut::Collected(n, left) => {
                w.u8(11);
                w.u32(*n);
                w.u8(u8::from(*left));
            }
            TxnOut::Found(b) => {
                w.u8(8);
                w.u8(u8::from(*b));
            }
            TxnOut::OnePhase(o) => {
                w.u8(7);
                match o {
                    OnePhase::Done => w.u8(0),
                    OnePhase::Locked(k, i) => {
                        w.u8(1);
                        w.bytes(k);
                        i.write(&mut w);
                    }
                    OnePhase::TooOld(ts) => {
                        w.u8(2);
                        w.u64(ts.raw());
                    }
                    OnePhase::Pushed(ts) => {
                        w.u8(3);
                        w.u64(ts.raw());
                    }
                }
            }
        }
        w.0
    }

    /// From a command's result's bytes.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Reader::new(b);
        let r = &mut r;
        let out = match r.u8()? {
            1 => TxnOut::Written(match r.u8()? {
                0 => Written::Done(ts(r)?),
                1 => Written::Locked(Intent::read(r)?),
                2 => Written::TooOld(ts(r)?),
                _ => return None,
            }),
            2 => TxnOut::Read(read_read_out(r)?),
            9 => {
                let n = r.u32()?;
                TxnOut::Reads((0..n).map(|_| read_read_out(r)).collect::<Option<_>>()?)
            }
            3 => TxnOut::Resolved(read_bool(r)?),
            4 => TxnOut::Record(match r.u8()? {
                0 => None,
                1 => Some(Record::read(r)?),
                _ => return None,
            }),
            5 => TxnOut::Scanned(read_scan_out(r)?),
            10 => {
                let n = r.u32()?;
                TxnOut::Scans((0..n).map(|_| read_scan_out(r)).collect::<Option<_>>()?)
            }
            6 => TxnOut::Refreshed(read_bool(r)?),
            8 => TxnOut::Found(read_bool(r)?),
            11 => TxnOut::Collected(r.u32()?, read_bool(r)?),
            7 => TxnOut::OnePhase(match r.u8()? {
                0 => OnePhase::Done,
                1 => OnePhase::Locked(r.bytes()?.to_vec(), Intent::read(r)?),
                2 => OnePhase::TooOld(ts(r)?),
                3 => OnePhase::Pushed(ts(r)?),
                _ => return None,
            }),
            _ => return None,
        };
        r.done().then_some(out)
    }
}

/// Whether a transaction ranked `(a_ts, a)` is older than one ranked
/// `(b_ts, b)`: the earlier timestamp, then the lower id.
pub fn older(a_ts: Hybrid, a: TxnId, b_ts: Hybrid, b: TxnId) -> bool {
    (a_ts, a) < (b_ts, b)
}

/// `op` applied to a range's keys (its state machine's turn), `floor`
/// the range's scan floor (raised by scans and refreshes of spans), `gone`
/// the threshold it is collected up to, `over` counted up by the versions
/// written over.
pub fn apply(
    t: &mut dyn KvTxn,
    floor: &mut Mark,
    gone: &mut Hybrid,
    over: &mut u64,
    op: &TxnOp,
) -> Result<TxnOut> {
    if let Some(out) = below(t, op, *gone)? {
        return Ok(out);
    }
    Ok(match op {
        TxnOp::Collect {
            threshold,
            keys,
            most,
            records,
            ..
        } => {
            *gone = (*gone).max(*threshold);
            let (removed, left) = collect(t, keys, *gone, *most)?;
            let removed = removed + collect_records(t, records, *gone)?;
            TxnOut::Collected(removed, left)
        }
        TxnOp::Write { key, intent } => TxnOut::Written(write(t, floor, over, key, intent)?),
        TxnOp::Read {
            key,
            ts,
            limit,
            txn,
        } => TxnOut::Read(read(t, key, *ts, *limit, *txn)?),
        TxnOp::Reads {
            keys,
            ts,
            limit,
            txn,
        } => TxnOut::Reads(
            keys.iter()
                .map(|k| read(t, k, *ts, *limit, *txn))
                .collect::<Result<_>>()?,
        ),
        TxnOp::Scans {
            spans,
            ts,
            limit,
            txn,
            max,
        } => TxnOut::Scans(
            spans
                .iter()
                .map(|(a, b)| scan(t, floor, a, Some(b), *ts, *limit, *txn, *max))
                .collect::<Result<_>>()?,
        ),
        TxnOp::Scan {
            start,
            end,
            ts,
            limit,
            txn,
            max,
        } => TxnOut::Scanned(scan(
            t,
            floor,
            start,
            end.as_deref(),
            *ts,
            *limit,
            *txn,
            *max,
        )?),
        TxnOp::Refresh {
            start,
            end,
            from,
            to,
            txn,
        } => TxnOut::Refreshed(refresh(
            t,
            floor,
            start,
            end.as_ref().map(|e| e.as_deref()),
            *from,
            *to,
            *txn,
        )?),
        TxnOp::Resolve { key, txn, outcome } => TxnOut::Resolved(resolve(t, key, *txn, *outcome)?),
        TxnOp::OnePhase {
            txn,
            ts,
            writes,
            above,
        } => TxnOut::OnePhase(one_phase(t, floor, over, *txn, *ts, writes, *above)?),
        TxnOp::Query {
            key,
            txn,
            ts,
            by,
            prevent,
        } => TxnOut::Found(query(t, key, *txn, *ts, (*prevent).then_some(*by))?),
        TxnOp::Record { anchor, txn, op } => {
            let now = record(t, anchor, *txn)?;
            if now.is_none()
                && let Some(out) = forgotten(*txn, op, *gone)
            {
                return Ok(TxnOut::Record(out));
            }
            let mut next = record_change(now.as_ref(), *txn, op, *gone);
            if next != now
                && let Some(r) = &next
            {
                // (Something to collect one day, as a version written over.)
                *over += u64::from(now.is_none());
                set_record(t, anchor, *txn, r)?;
            }
            if let Some(r) = &mut next {
                r.writes.clear();
            }
            TxnOut::Record(next)
        }
    })
}

/// Whether `txn`'s intent is on `k` at or below `ts`; if not, `k`
/// marked read at `ts` by `by` — a write of the intent at or below `ts`
/// afterwards is pushed above it, so a staging record recovered as
/// aborted can never have committed (CockroachDB's prevention of an
/// in-flight write).
pub fn query(
    t: &mut dyn KvTxn,
    k: &[u8],
    txn: TxnId,
    ts: Hybrid,
    by: Option<TxnId>,
) -> Result<bool> {
    if intent(t, k)?.is_some_and(|i| i.txn == txn && i.ts <= ts) {
        return Ok(true);
    }
    // (Marked as another's read even if `by` is `txn`: its own late
    // write must be pushed too.)
    if let Some(by) = by {
        raise_mark(t, k, ts, if by == txn { 0 } else { by })?;
    }
    Ok(false)
}

/// The answer of `op` on transaction `txn`'s record where there is none
/// and its range, collected up to `gone`, may have had one (*Records too*,
/// above).  `None`: there never was.
fn forgotten(txn: TxnId, op: &RecordOp, gone: Hybrid) -> Option<Option<Record>> {
    if gone == Hybrid::ZERO {
        return None;
    }
    let aborted = |ts| {
        Some(Record {
            status: Status::Aborted,
            ts,
            rank: Hybrid::ZERO,
            heartbeat: Hybrid::ZERO,
            writes: Vec::new(),
        })
    };
    match op {
        RecordOp::Begin { ts: rank, .. } | RecordOp::Stage { rank, .. } if *rank <= gone => {
            Some(aborted(Hybrid::from_raw(u64::MAX)))
        }
        // (An intent is written at or above its transaction's rank; a
        // coordinator asking of its own gives the rank.)
        RecordOp::Push { pusher, since, .. } if *since <= gone => Some(if *pusher == txn {
            None
        } else {
            aborted(Hybrid::ZERO)
        }),
        _ => None,
    }
}

/// A record (`None`: none) after `op`, in a range collected up to `gone`.
fn record_change(now: Option<&Record>, txn: TxnId, op: &RecordOp, gone: Hybrid) -> Option<Record> {
    let open = now.is_none_or(|r| !r.ended());
    let aborted = |r: Option<&Record>| Record {
        status: Status::Aborted,
        ts: r.map_or(Hybrid::ZERO, |r| r.ts),
        rank: r.map_or(Hybrid::ZERO, |r| r.rank),
        heartbeat: r.map_or(Hybrid::ZERO, |r| r.heartbeat),
        writes: Vec::new(),
    };
    match (op, now) {
        (RecordOp::Begin { ts, now: at }, None) => Some(Record {
            status: Status::Pending,
            ts: *ts,
            rank: *ts,
            heartbeat: *at,
            writes: Vec::new(),
        }),
        (RecordOp::Heartbeat { now: at }, Some(r)) if open => Some(Record {
            heartbeat: r.heartbeat.max(*at),
            ..r.clone()
        }),
        (
            RecordOp::Stage {
                ts,
                rank,
                now: at,
                writes,
            },
            _,
        ) => match now {
            None => Some(Record {
                status: Status::Staging(writes.clone()),
                ts: *ts,
                rank: *rank,
                heartbeat: *at,
                writes: Vec::new(),
            }),
            Some(r) if r.status == Status::Pending || (r.staging() && r.ts <= *ts) => {
                Some(Record {
                    status: Status::Staging(writes.clone()),
                    ts: *ts,
                    rank: r.rank,
                    heartbeat: r.heartbeat.max(*at),
                    writes: Vec::new(),
                })
            }
            Some(r) => Some(r.clone()),
        },
        (RecordOp::Recover { ts, commit }, Some(r)) if r.staging() && r.ts == *ts => {
            Some(if *commit {
                Record {
                    status: Status::Committed,
                    ts: r.ts,
                    rank: r.rank,
                    heartbeat: r.heartbeat,
                    writes: match &r.status {
                        Status::Staging(w) if gone != Hybrid::ZERO => w.clone(),
                        _ => Vec::new(),
                    },
                }
            } else {
                aborted(Some(r))
            })
        }
        (RecordOp::End { outcome }, _) if open => Some(match outcome {
            Outcome::Commit(at) => Record {
                status: Status::Committed,
                ts: *at,
                rank: now.map_or(Hybrid::ZERO, |r| r.rank),
                heartbeat: now.map_or(Hybrid::ZERO, |r| r.heartbeat),
                writes: Vec::new(),
            },
            Outcome::Abort => aborted(now),
        }),
        (
            RecordOp::Push {
                pusher,
                pusher_ts,
                now: at,
                expiry,
                since,
            },
            _,
        ) if open => {
            let silent = |last: Hybrid| at.micros() > last.micros().saturating_add(*expiry);
            let abort = match now {
                None => silent(*since),
                Some(r) => {
                    r.status == Status::Pending
                        && (silent(r.heartbeat) || older(*pusher_ts, *pusher, r.rank, txn))
                }
            };
            if abort {
                let mut r = aborted(now);
                // (At or above the rank not known here.)
                if now.is_none() && gone != Hybrid::ZERO {
                    r.rank = *since;
                }
                Some(r)
            } else {
                now.cloned()
            }
        }
        _ => now.cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_kv::{Database, Kv as _, Options, TxnOptions};

    fn db() -> Database {
        Database::open_in_memory(Options::in_memory()).unwrap()
    }

    fn at(n: u64) -> Hybrid {
        Hybrid::at(n)
    }

    /// A record after `op`, its range never collected.
    fn changed(now: Option<&Record>, txn: TxnId, op: &RecordOp) -> Option<Record> {
        record_change(now, txn, op, Hybrid::ZERO)
    }

    fn intent_of(txn: TxnId, ts: u64, v: Option<&[u8]>) -> Intent {
        Intent {
            txn,
            ts: at(ts),
            anchor: b"a".to_vec(),
            value: v.map(<[u8]>::to_vec),
        }
    }

    /// [`scan`] as it was before #39: key by key, each looked up apart.
    fn scan_by_keys(
        t: &dyn KvTxn,
        start: &[u8],
        end: Option<&[u8]>,
        ts: Hybrid,
        limit: Hybrid,
        txn: Option<TxnId>,
        max: u32,
    ) -> Scan {
        let limit = limit.max(ts);
        let (mut from, to) = span(start, end);
        let mut rows = Vec::new();
        let mut resume = None;
        while let Some(k) = next_key(t, &from, &to).unwrap() {
            if rows.len() >= max.max(1) as usize {
                resume = Some(k);
                break;
            }
            match look(t, &k, ts, limit, txn).unwrap() {
                Read::Value(Some(v), _) => rows.push((k.clone(), v)),
                Read::Value(None, _) => {}
                Read::Locked(i) => return Scan::Locked(k, i),
                Read::Uncertain(at) => return Scan::Uncertain(at),
            }
            from = after(&k);
        }
        Scan::Rows(rows, resume)
    }

    /// The one-pass scan (#39) reads as the key-by-key one did: random
    /// intents (own, others', above and below the uncertainty limit),
    /// versions and deletions, records and marks, on keys with zero
    /// bytes and prefixes of one another; random spans, timestamps,
    /// limits, readers and page sizes.
    #[test]
    fn a_scan_in_one_pass_reads_as_key_by_key() {
        let keys: Vec<&[u8]> = vec![
            b"",
            b"\x00",
            b"\x00\x00",
            b"\x00\xff",
            b"a",
            b"a\x00",
            b"a\x00b",
            b"ab",
            b"abc",
            b"b",
            b"\xff",
            b"\xff\xff",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..200 {
            let db = db();
            let mut t = db.begin(TxnOptions::default()).unwrap();
            for k in &keys {
                for _ in 0..rand(4) {
                    let v = (rand(4) > 0).then(|| format!("v{round}{}", rand(100)).into_bytes());
                    put_version(&mut *t, k, at(1 + rand(20)), v.as_deref()).unwrap();
                }
                if rand(3) == 0 {
                    let v = (rand(3) > 0).then(|| b"i".as_slice());
                    let i = intent_of(1 + u128::from(rand(3) as u8), 1 + rand(20), v);
                    t.put(&kind_key(k, INTENT), &i.encode()).unwrap();
                }
                if rand(4) == 0 {
                    t.put(&record_key(k, 7), b"record").unwrap();
                }
                if rand(4) == 0 {
                    raise_mark(&mut *t, k, at(rand(20)), 5).unwrap();
                }
            }
            for _ in 0..40 {
                let a = keys[rand(keys.len() as u64) as usize];
                let b = keys[rand(keys.len() as u64) as usize];
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                let end = (rand(4) > 0).then_some(end);
                let now = rand(22);
                let ts = at(now);
                let limit = at(now + rand(5));
                let txn = (rand(2) == 0).then(|| 1 + u128::from(rand(3) as u8));
                let max = [1, 2, 3, 100][rand(4) as usize];
                let want = scan_by_keys(&*t, start, end, ts, limit, txn, max);
                let mut floor = Mark::default();
                let got = scan(&mut *t, &mut floor, start, end, ts, limit, txn, max).unwrap();
                assert_eq!(
                    got, want,
                    "round {round}: [{start:?}, {end:?}) at {ts:?} up to {limit:?} by {txn:?}, {max} a page"
                );
            }
        }
    }

    #[test]
    fn keys_keep_their_order_and_their_spans() {
        let keys: Vec<&[u8]> = vec![
            b"",
            b"\x00",
            b"\x00\x00",
            b"\x00\x01",
            b"\x00\xff",
            b"a",
            b"a\x00",
            b"a\x00b",
            b"ab",
            b"\xff",
        ];
        for w in keys.windows(2) {
            assert!(
                kind_key(w[0], 0) < kind_key(w[1], 0),
                "{:?} {:?}",
                w[0],
                w[1]
            );
            assert!(after(w[0]) < span(w[1], None).0, "{:?} {:?}", w[0], w[1]);
            let (s, e) = span(w[0], Some(w[1]));
            for k in [
                kind_key(w[0], INTENT),
                version_key(w[0], at(5)),
                record_key(w[0], 9),
                kind_key(w[0], MARK),
            ] {
                assert!(s <= k && k < e, "{:?}", w[0]);
            }
            assert!(kind_key(w[1], INTENT) >= e);
        }
        for k in keys {
            assert_eq!(key_of(&version_key(k, at(3))), Some(k.to_vec()));
            assert_eq!(key_of(&record_key(k, 3)), Some(k.to_vec()));
            assert_eq!(key_of(&kind_key(k, MARK)), Some(k.to_vec()));
        }
        assert!(span(b"\xff\xff", None).1 > kind_key(b"\xff\xff\xff", INTENT));
    }

    #[test]
    fn marks_rise_and_push() {
        let mut m = Mark::default();
        assert_eq!(m.push(at(5), 1), at(5));
        assert!(m.raise(at(10), 1));
        assert!(!m.raise(at(9), 2));
        assert_eq!(m.push(at(10), 1), at(10), "its own read");
        assert_eq!(m.push(at(10), 2), at(10).next());
        assert_eq!(m.push(at(5), 1), at(10).next());
        assert_eq!(m.push(at(11), 2), at(11));
        assert!(m.raise(at(10), 2), "a second reader at the same time");
        assert_eq!(m.push(at(10), 1), at(10).next());
        assert!(!m.raise(at(10), 1));
        assert_eq!(m.txn, 0);
    }

    #[test]
    fn intents_versions_and_their_resolution() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let f = Mark::default();
        let k = b"k";
        let rd = |t: &mut dyn KvTxn, ts: u64, txn| read(t, k, at(ts), at(ts), txn).unwrap();
        assert_eq!(rd(t, 1, None), Read::Value(None, None));
        // Transaction 1 writes at 10; others reading at or above it are
        // held, below it see nothing; it sees its own.
        assert_eq!(
            write(t, &f, &mut 0, k, &intent_of(1, 10, Some(b"one"))).unwrap(),
            Written::Done(at(10))
        );
        assert!(matches!(rd(t, 10, Some(2)), Read::Locked(i) if i.txn == 1));
        assert_eq!(rd(t, 9, None), Read::Value(None, None));
        assert_eq!(rd(t, 1, Some(1)), Read::Value(Some(b"one".to_vec()), None));
        assert!(matches!(
            write(t, &f, &mut 0, k, &intent_of(2, 20, Some(b"two"))).unwrap(),
            Written::Locked(i) if i.txn == 1
        ));
        // Rewritten by its own: not below its earlier.
        assert_eq!(
            write(t, &f, &mut 0, k, &intent_of(1, 10, Some(b"uno"))).unwrap(),
            Written::Done(at(10))
        );
        assert!(resolve(t, k, 1, Outcome::Commit(at(15))).unwrap());
        assert!(!resolve(t, k, 1, Outcome::Commit(at(15))).unwrap(), "once");
        assert_eq!(rd(t, 14, None), Read::Value(None, None));
        assert_eq!(
            rd(t, 15, None),
            Read::Value(Some(b"uno".to_vec()), Some(at(15)))
        );
        assert_eq!(
            write(t, &f, &mut 0, k, &intent_of(2, 15, Some(b"two"))).unwrap(),
            Written::TooOld(at(15))
        );
        // Uncertain: a version above the read but within its limit.
        assert_eq!(
            read(t, k, at(14), at(20), None).unwrap(),
            Read::Uncertain(at(15))
        );
        // A delete committed at 30, a write aborted.
        assert_eq!(
            write(t, &f, &mut 0, k, &intent_of(3, 30, None)).unwrap(),
            Written::Done(at(30))
        );
        assert!(resolve(t, k, 3, Outcome::Commit(at(30))).unwrap());
        assert_eq!(
            write(t, &f, &mut 0, k, &intent_of(4, 40, Some(b"four"))).unwrap(),
            Written::Done(at(40))
        );
        assert!(resolve(t, k, 4, Outcome::Abort).unwrap());
        assert_eq!(rd(t, 50, None), Read::Value(None, Some(at(30))));
        assert_eq!(
            rd(t, 29, None),
            Read::Value(Some(b"uno".to_vec()), Some(at(15)))
        );
        assert_eq!(newest(t, k).unwrap(), Some(at(30)));
        // A neighbour key's versions never seen through `k`.
        assert_eq!(
            write(t, &f, &mut 0, b"k\x00", &intent_of(5, 60, Some(b"x"))).unwrap(),
            Written::Done(at(60))
        );
        assert!(resolve(t, b"k\x00", 5, Outcome::Commit(at(60))).unwrap());
        assert_eq!(newest(t, k).unwrap(), Some(at(30)));
    }

    #[test]
    fn reads_push_later_writes_above_them() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let mut floor = Mark::default();
        // Read at 20 by 5: another's write at 10 lands just above 20; 5's
        // own at 20 stays.
        read(t, b"k", at(20), at(20), Some(5)).unwrap();
        assert_eq!(mark(t, b"k").unwrap(), Mark { ts: at(20), txn: 5 });
        assert_eq!(
            write(t, &floor, &mut 0, b"j", &intent_of(5, 20, Some(b"y"))).unwrap(),
            Written::Done(at(20))
        );
        assert_eq!(
            write(t, &floor, &mut 0, b"k", &intent_of(1, 10, Some(b"x"))).unwrap(),
            Written::Done(at(20).next())
        );
        // A scan at 30 meets the intent; once resolved, reads; raises the
        // floor: every key's write lands above it.
        let sc = |t: &mut dyn KvTxn, floor: &mut Mark, max| {
            scan(t, floor, b"k", None, at(30), at(30), None, max).unwrap()
        };
        assert!(matches!(sc(t, &mut floor, 10), Scan::Locked(k, i) if i.txn == 1 && k == b"k"));
        assert_eq!(floor, Mark::default(), "not read");
        assert!(resolve(t, b"k", 1, Outcome::Commit(at(25))).unwrap());
        assert_eq!(
            sc(t, &mut floor, 10),
            Scan::Rows(vec![(b"k".to_vec(), b"x".to_vec())], None)
        );
        assert_eq!(floor.ts, at(30));
        assert_eq!(
            write(t, &floor, &mut 0, b"z", &intent_of(2, 10, Some(b"y"))).unwrap(),
            Written::Done(at(30).next())
        );
        // A partial scan: where to go on from.
        resolve(t, b"z", 2, Outcome::Commit(at(31))).unwrap();
        assert_eq!(
            scan(t, &mut floor, b"k", None, at(40), at(40), None, 1).unwrap(),
            Scan::Rows(vec![(b"k".to_vec(), b"x".to_vec())], Some(b"z".to_vec()))
        );
        // One phase: refused while a push is needed, done when not.
        let ws = vec![(b"q".to_vec(), Some(b"1".to_vec()))];
        assert_eq!(
            one_phase(t, &floor, &mut 0, 3, at(39), &ws, Hybrid::ZERO).unwrap(),
            OnePhase::Pushed(at(40).next())
        );
        assert_eq!(
            one_phase(t, &floor, &mut 0, 3, at(41), &ws, Hybrid::ZERO).unwrap(),
            OnePhase::Done
        );
        assert_eq!(
            one_phase(t, &floor, &mut 0, 4, at(41), &ws, Hybrid::ZERO).unwrap(),
            OnePhase::TooOld(at(41))
        );
        assert_eq!(
            read(t, b"q", at(41), at(41), None).unwrap(),
            Read::Value(Some(b"1".to_vec()), Some(at(41)))
        );
    }

    #[test]
    fn refreshes_see_what_changed() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let mut floor = Mark::default();
        write(t, &floor, &mut 0, b"b", &intent_of(1, 10, Some(b"x"))).unwrap();
        resolve(t, b"b", 1, Outcome::Commit(at(10))).unwrap();
        // Read at 5 by txn 9: refreshing to 8 is clean, to 12 not.
        assert!(refresh(t, &mut floor, b"b", None, at(5), at(8), 9).unwrap());
        assert_eq!(mark(t, b"b").unwrap(), Mark { ts: at(8), txn: 9 });
        assert!(!refresh(t, &mut floor, b"b", None, at(5), at(12), 9).unwrap());
        assert!(!refresh(t, &mut floor, b"a", Some(Some(b"c")), at(5), at(12), 9).unwrap());
        assert_eq!(floor, Mark::default());
        assert!(refresh(t, &mut floor, b"a", Some(Some(b"c")), at(10), at(12), 9).unwrap());
        assert!(refresh(t, &mut floor, b"c", Some(None), at(1), at(40), 9).unwrap());
        assert_eq!(floor, Mark { ts: at(40), txn: 9 });
        // Another's intent in the window: not clean; one's own: clean.
        write(t, &floor, &mut 0, b"d", &intent_of(2, 50, Some(b"y"))).unwrap();
        assert!(!refresh(t, &mut floor, b"d", None, at(1), at(60), 9).unwrap());
        assert!(refresh(t, &mut floor, b"d", None, at(1), at(60), 2).unwrap());
    }

    #[test]
    fn records_change_only_while_open() {
        let rec = |status, ts, hb| Record {
            status,
            ts: at(ts),
            rank: at(10),
            heartbeat: at(hb),
            writes: Vec::new(),
        };
        let p = rec(Status::Pending, 10, 10);
        let begin = |ts| RecordOp::Begin {
            ts: at(ts),
            now: at(ts),
        };
        assert_eq!(changed(None, 9, &begin(10)), Some(p.clone()));
        assert_eq!(changed(Some(&p), 9, &begin(20)), Some(p.clone()));
        let hb = changed(Some(&p), 9, &RecordOp::Heartbeat { now: at(15) }).unwrap();
        assert_eq!(hb, rec(Status::Pending, 10, 15));
        // Wound-wait: an older pusher aborts it; a younger does not,
        // unless it is abandoned.
        let push = |by_ts: u64, by: TxnId, now: u64| RecordOp::Push {
            pusher: by,
            pusher_ts: at(by_ts),
            now: at(now),
            expiry: 100,
            since: at(10),
        };
        let aborted = |r: Option<Record>| r.is_some_and(|r| r.status == Status::Aborted);
        assert!(aborted(changed(Some(&hb), 9, &push(9, 1, 16))));
        assert!(!aborted(changed(Some(&hb), 9, &push(11, 1, 16))));
        assert!(!aborted(changed(Some(&hb), 9, &push(10, 10, 16))));
        assert!(aborted(changed(Some(&hb), 9, &push(10, 8, 16))));
        assert!(
            aborted(changed(Some(&hb), 9, &push(11, 1, 116))),
            "abandoned"
        );
        // None: its intent recent, its record may be on its way — left;
        // its intent old, aborted (a late stage finds it so).
        assert_eq!(changed(None, 9, &push(11, 1, 16)), None);
        assert!(aborted(changed(None, 9, &push(11, 1, 111))), "never begun");
        // Staging: not wounded, not aborted when silent (its recovery
        // decides); staged again higher, not lower; it ends.
        let stage = |ts| RecordOp::Stage {
            ts: at(ts),
            rank: at(1),
            now: at(16),
            writes: vec![b"k".to_vec()],
        };
        let st = changed(Some(&hb), 9, &stage(20)).unwrap();
        assert_eq!(st.status, Status::Staging(vec![b"k".to_vec()]));
        assert_eq!((st.ts, st.rank, st.heartbeat), (at(20), at(10), at(16)));
        for p in [push(1, 1, 17), push(11, 1, 999)] {
            assert_eq!(changed(Some(&st), 9, &p), Some(st.clone()));
        }
        assert_eq!(changed(Some(&st), 9, &stage(15)), Some(st.clone()));
        assert_eq!(changed(Some(&st), 9, &stage(25)).unwrap().ts, at(25));
        // Made by its stage when none is there, ranked as it says.
        let made = changed(None, 9, &stage(20)).unwrap();
        assert_eq!((made.ts, made.rank), (at(20), at(1)));
        // Recovered: only as staged at that timestamp.
        let rec_op = |ts, commit| RecordOp::Recover { ts: at(ts), commit };
        assert_eq!(changed(Some(&st), 9, &rec_op(19, true)), Some(st.clone()));
        assert_eq!(
            changed(Some(&st), 9, &rec_op(20, true)).unwrap().status,
            Status::Committed
        );
        assert!(aborted(changed(Some(&st), 9, &rec_op(20, false))));
        assert_eq!(changed(Some(&p), 9, &rec_op(10, false)), Some(p.clone()));
        let c = changed(
            Some(&st),
            9,
            &RecordOp::End {
                outcome: Outcome::Commit(at(20)),
            },
        )
        .unwrap();
        // (Its stage said it was alive at 16.)
        assert_eq!(c, rec(Status::Committed, 20, 16));
        // Ended: nothing changes it.
        for op in [
            RecordOp::End {
                outcome: Outcome::Abort,
            },
            push(1, 1, 999),
            begin(1),
            RecordOp::Heartbeat { now: at(99) },
        ] {
            assert_eq!(changed(Some(&c), 9, &op), Some(c.clone()));
        }
        // Aborted before it began: a late begin finds it aborted.
        let a = changed(
            None,
            9,
            &RecordOp::End {
                outcome: Outcome::Abort,
            },
        );
        assert!(aborted(a.clone()));
        assert!(aborted(changed(a.as_ref(), 9, &begin(1))));
    }

    #[test]
    fn records_are_stored_beside_their_anchor() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let mut f = Mark::default();
        let op = |op| TxnOp::Record {
            anchor: b"a".to_vec(),
            txn: 7,
            op,
        };
        assert_eq!(
            apply(t, &mut f, &mut { Hybrid::ZERO }, &mut 0, &op(RecordOp::Get)).unwrap(),
            TxnOut::Record(None)
        );
        let begun = apply(
            t,
            &mut f,
            &mut { Hybrid::ZERO },
            &mut 0,
            &op(RecordOp::Begin {
                ts: at(5),
                now: at(6),
            }),
        )
        .unwrap();
        assert_eq!(
            apply(t, &mut f, &mut { Hybrid::ZERO }, &mut 0, &op(RecordOp::Get)).unwrap(),
            begun
        );
        assert_eq!(entries(t, b"a", Some(b"a\x00")).unwrap().len(), 1);
        assert_eq!(record(t, b"a", 8).unwrap(), None);
    }

    #[test]
    fn a_query_finds_an_intent_or_prevents_it() {
        let db = db();
        let mut tx = db.begin(TxnOptions::default()).unwrap();
        let t = tx.as_mut();
        let floor = Mark::default();
        write(t, &floor, &mut 0, b"a", &intent_of(5, 10, Some(b"x"))).unwrap();
        assert!(query(t, b"a", 5, at(10), Some(9)).unwrap());
        assert!(query(t, b"a", 5, at(12), Some(9)).unwrap());
        // Above the staged timestamp: not there.
        assert!(!query(t, b"a", 5, at(9), Some(9)).unwrap());
        // A look only: not there, and nothing changed — written later,
        // it lands where it was meant to.
        assert!(!query(t, b"d", 5, at(20), None).unwrap());
        assert_eq!(
            write(t, &floor, &mut 0, b"d", &intent_of(5, 15, Some(b"z"))).unwrap(),
            Written::Done(at(15))
        );
        // Not written yet: prevented — written later, it lands above.
        assert!(!query(t, b"b", 5, at(20), Some(9)).unwrap());
        assert_eq!(
            write(t, &floor, &mut 0, b"b", &intent_of(5, 15, Some(b"y"))).unwrap(),
            Written::Done(at(20).next())
        );
        assert!(!query(t, b"b", 5, at(20), Some(9)).unwrap());
        // Its own recovery prevents its own late write too.
        assert!(!query(t, b"c", 5, at(20), Some(5)).unwrap());
        assert_eq!(
            write(t, &floor, &mut 0, b"c", &intent_of(5, 15, None)).unwrap(),
            Written::Done(at(20).next())
        );
    }

    /// A write asked again leaves its own intent where it stands (gh
    /// #47): moved above a read since, an intent a staging record counts
    /// as written would leave the staged timestamp after the commit was
    /// answered, and a recovery find it missing and abort a transaction
    /// told committed.  A write at a later timestamp — a later round's,
    /// its transaction moved — moves it.
    #[test]
    fn a_write_asked_again_leaves_its_intent_where_it_is() {
        let db = db();
        let mut tx = db.begin(TxnOptions::default()).unwrap();
        let t = tx.as_mut();
        let floor = Mark::default();
        let i = intent_of(5, 10, Some(b"x"));
        assert_eq!(
            write(t, &floor, &mut 0, b"a", &i).unwrap(),
            Written::Done(at(10))
        );
        // Read since by another, above it.
        raise_mark(t, b"a", at(30), 9).unwrap();
        assert_eq!(
            write(t, &floor, &mut 0, b"a", &i).unwrap(),
            Written::Done(at(10))
        );
        assert_eq!(intent(t, b"a").unwrap().map(|i| i.ts), Some(at(10)));
        assert!(
            query(t, b"a", 5, at(10), Some(9)).unwrap(),
            "where its staged record counts it"
        );
        assert_eq!(
            write(t, &floor, &mut 0, b"a", &intent_of(5, 40, Some(b"x"))).unwrap(),
            Written::Done(at(40))
        );
        assert_eq!(
            write(t, &floor, &mut 0, b"a", &i).unwrap(),
            Written::Done(at(40))
        );
    }

    #[test]
    fn ops_and_outs_round_trip() {
        let i = intent_of(3, 4, Some(b"v"));
        let r = Record {
            status: Status::Staging(vec![b"a".to_vec(), Vec::new()]),
            ts: at(1),
            rank: at(3),
            heartbeat: at(2),
            writes: Vec::new(),
        };
        let rec = |op| TxnOp::Record {
            anchor: b"a".to_vec(),
            txn: 3,
            op,
        };
        for op in [
            TxnOp::Collect {
                start: b"a".to_vec(),
                threshold: at(7),
                keys: vec![b"a".to_vec(), Vec::new(), b"k\x00".to_vec()],
                most: 9,
                records: vec![],
            },
            TxnOp::Write {
                key: b"k".to_vec(),
                intent: i.clone(),
            },
            TxnOp::Read {
                key: b"k".to_vec(),
                ts: at(4),
                limit: at(9),
                txn: None,
            },
            TxnOp::Read {
                key: Vec::new(),
                ts: at(4),
                limit: at(4),
                txn: Some(u128::MAX),
            },
            TxnOp::Reads {
                keys: vec![b"a".to_vec(), Vec::new(), b"k".to_vec()],
                ts: at(4),
                limit: at(6),
                txn: Some(3),
            },
            TxnOp::Reads {
                keys: Vec::new(),
                ts: at(4),
                limit: at(4),
                txn: None,
            },
            TxnOp::Scans {
                spans: vec![(b"a".to_vec(), b"b".to_vec()), (Vec::new(), b"z".to_vec())],
                ts: at(4),
                limit: at(6),
                txn: Some(9),
                max: 64,
            },
            TxnOp::Scans {
                spans: Vec::new(),
                ts: at(4),
                limit: at(4),
                txn: None,
                max: 0,
            },
            TxnOp::Scan {
                start: Vec::new(),
                end: Some(b"z".to_vec()),
                ts: at(4),
                limit: at(4),
                txn: Some(7),
                max: 10,
            },
            TxnOp::Scan {
                start: Vec::new(),
                end: None,
                ts: at(4),
                limit: at(4),
                txn: None,
                max: 1,
            },
            TxnOp::Refresh {
                start: b"k".to_vec(),
                end: None,
                from: at(1),
                to: at(2),
                txn: 3,
            },
            TxnOp::Refresh {
                start: b"k".to_vec(),
                end: Some(None),
                from: at(1),
                to: at(2),
                txn: 3,
            },
            TxnOp::Resolve {
                key: b"k".to_vec(),
                txn: 3,
                outcome: Outcome::Commit(at(6)),
            },
            TxnOp::Resolve {
                key: b"k".to_vec(),
                txn: 3,
                outcome: Outcome::Abort,
            },
            TxnOp::OnePhase {
                txn: 3,
                ts: at(5),
                writes: vec![(b"a".to_vec(), None), (b"b".to_vec(), Some(b"1".to_vec()))],
                above: Hybrid::ZERO,
            },
            TxnOp::OnePhase {
                txn: 3,
                ts: at(5),
                writes: vec![(b"a".to_vec(), None)],
                above: at(9),
            },
            rec(RecordOp::Begin {
                ts: at(1),
                now: at(2),
            }),
            rec(RecordOp::Heartbeat { now: at(2) }),
            rec(RecordOp::Stage {
                ts: at(2),
                rank: at(1),
                now: at(3),
                writes: vec![b"x".to_vec()],
            }),
            rec(RecordOp::Recover {
                ts: at(2),
                commit: true,
            }),
            TxnOp::Query {
                key: b"k".to_vec(),
                txn: 3,
                ts: at(2),
                by: 4,
                prevent: true,
            },
            TxnOp::Query {
                key: b"k".to_vec(),
                txn: 3,
                ts: at(2),
                by: 4,
                prevent: false,
            },
            rec(RecordOp::End {
                outcome: Outcome::Abort,
            }),
            rec(RecordOp::Push {
                pusher: 1,
                pusher_ts: at(2),
                now: at(3),
                expiry: 4,
                since: at(1),
            }),
            rec(RecordOp::Get),
        ] {
            let mut w = Writer::default();
            op.encode(&mut w);
            let mut rd = Reader::new(&w.0);
            assert_eq!(TxnOp::decode(&mut rd), Some(op));
            assert!(rd.done());
        }
        for out in [
            TxnOut::Written(Written::Done(at(3))),
            TxnOut::Written(Written::Locked(i.clone())),
            TxnOut::Written(Written::TooOld(at(3))),
            TxnOut::Read(Read::Value(None, None)),
            TxnOut::Read(Read::Value(Some(Vec::new()), Some(at(2)))),
            TxnOut::Read(Read::Locked(i.clone())),
            TxnOut::Read(Read::Uncertain(at(8))),
            TxnOut::Reads(vec![
                Read::Value(None, None),
                Read::Locked(i.clone()),
                Read::Value(Some(b"v".to_vec()), Some(at(2))),
                Read::Uncertain(at(8)),
            ]),
            TxnOut::Reads(Vec::new()),
            TxnOut::Scans(vec![
                Scan::Rows(vec![(b"k".to_vec(), b"v".to_vec())], Some(b"l".to_vec())),
                Scan::Rows(Vec::new(), None),
                Scan::Uncertain(at(5)),
            ]),
            TxnOut::Scans(Vec::new()),
            TxnOut::Scanned(Scan::Rows(
                vec![(b"a".to_vec(), b"1".to_vec())],
                Some(b"b".to_vec()),
            )),
            TxnOut::Scanned(Scan::Rows(Vec::new(), None)),
            TxnOut::Scanned(Scan::Locked(b"k".to_vec(), i.clone())),
            TxnOut::Scanned(Scan::Uncertain(at(1))),
            TxnOut::Refreshed(false),
            TxnOut::Collected(5, true),
            TxnOut::Found(true),
            TxnOut::Resolved(true),
            TxnOut::OnePhase(OnePhase::Done),
            TxnOut::OnePhase(OnePhase::Locked(Vec::new(), i.clone())),
            TxnOut::OnePhase(OnePhase::TooOld(at(1))),
            TxnOut::OnePhase(OnePhase::Pushed(at(2))),
            TxnOut::Record(None),
            TxnOut::Record(Some(r)),
        ] {
            assert_eq!(TxnOut::decode(&out.encode()), Some(out));
        }
        assert_eq!(Intent::decode(&i.encode()), Some(i));
    }

    /// A key's versions as `(ts, value)`, newest first.
    fn versions(t: &dyn KvTxn, k: &[u8]) -> Vec<(u64, Option<Vec<u8>>)> {
        let (from, to) = (kind_key(k, VERSION), kind_key(k, VERSION + 1));
        t.scan(Bound::Included(&from), Bound::Excluded(&to))
            .unwrap()
            .map(|e| {
                let (key, v) = e.unwrap();
                let raw = u64::from_be_bytes(key[key.len() - 8..].try_into().unwrap());
                let ts = Hybrid::from_raw(!raw);
                (ts.micros(), read_value(&mut Reader::new(&v)).unwrap())
            })
            .collect()
    }

    #[test]
    fn a_collection_leaves_what_reads_from_its_threshold_see() {
        let db = db();
        let mut tx = db.begin(TxnOptions::default()).unwrap();
        let t = tx.as_mut();
        let put = |t: &mut dyn KvTxn, k: &[u8], ts, v: Option<&[u8]>| {
            put_version(t, k, at(ts), v).unwrap();
        };
        // Written over; deleted, then written; deleted; one version; one
        // newer than the threshold alone; a key whose name holds zeros.
        for ts in [10, 20, 30, 40] {
            put(t, b"a", ts, Some(&[ts as u8]));
        }
        put(t, b"b", 10, Some(b"x"));
        put(t, b"b", 20, None);
        put(t, b"b", 40, Some(b"y"));
        put(t, b"c", 10, Some(b"x"));
        put(t, b"c", 30, None);
        put(t, b"d", 10, Some(b"x"));
        put(t, b"e", 40, Some(b"x"));
        put(t, b"f\x00", 10, None);
        // Marks: of a key not there, below and above; beside a value.
        raise_mark(t, b"g", at(25), 7).unwrap();
        raise_mark(t, b"h", at(35), 7).unwrap();
        raise_mark(t, b"a", at(25), 7).unwrap();
        // Another's intent over versions to collect: it stays.
        let f = Mark::default();
        put(t, b"i", 10, Some(b"1"));
        put(t, b"i", 20, Some(b"2"));
        let theirs = intent_of(9, 25, Some(b"3"));
        assert_eq!(
            write(t, &f, &mut 0, b"i", &theirs).unwrap(),
            Written::Done(at(25))
        );

        let gone = at(30);
        let found = garbage(t, b"a", None, gone, 100, 1000).unwrap();
        let want: Vec<Vec<u8>> = [&b"a"[..], b"b", b"c", b"f\x00", b"g", b"i"]
            .iter()
            .map(|k| k.to_vec())
            .collect();
        assert_eq!((&found.keys, found.next), (&want, None));
        // The same, found a piece at a time.
        for (most, entries) in [(1, 1000), (100, 1), (2, 3)] {
            let (mut keys, mut from) = (Vec::new(), b"a".to_vec());
            loop {
                let g = garbage(t, &from, None, gone, most, entries).unwrap();
                keys.extend(g.keys);
                match g.next {
                    Some(n) => from = n,
                    None => break,
                }
            }
            assert_eq!(keys, want, "{most} {entries}");
        }

        let seen = |t: &mut dyn KvTxn| -> Vec<_> {
            [30, 35, 40, 50]
                .iter()
                .flat_map(|&ts| {
                    [
                        &b"a"[..],
                        b"b",
                        b"c",
                        b"d",
                        b"e",
                        b"f\x00",
                        b"g",
                        b"h",
                        b"i",
                    ]
                    .map(|k| match look(t, k, at(ts), at(ts), None).unwrap() {
                        Read::Value(v, _) => Read::Value(v, None),
                        r => r,
                    })
                })
                .collect()
        };
        let before = seen(t);
        // A few entries a command: every one between leaves the reads.
        let (mut floor, mut limit, mut over) = (Mark::default(), Hybrid::ZERO, 0);
        let mut rounds = 0;
        loop {
            let op = TxnOp::Collect {
                start: b"a".to_vec(),
                threshold: gone,
                keys: want.clone(),
                most: 1,
                records: vec![],
            };
            let out = apply(t, &mut floor, &mut limit, &mut over, &op).unwrap();
            assert_eq!(seen(t), before, "round {rounds}");
            rounds += 1;
            match out {
                TxnOut::Collected(_, false) => break,
                TxnOut::Collected(n, true) => assert!(n > 0, "no way on"),
                o => panic!("{o:?}"),
            }
            assert!(rounds < 100);
        }
        assert_eq!(limit, gone);
        assert_eq!(
            versions(t, b"a"),
            [(40, Some(vec![40])), (30, Some(vec![30]))]
        );
        assert_eq!(versions(t, b"b"), [(40, Some(b"y".to_vec()))]);
        assert_eq!(versions(t, b"i"), [(20, Some(b"2".to_vec()))]);
        assert_eq!(intent(t, b"i").unwrap(), Some(theirs));
        for k in [&b"c"[..], b"f\x00", b"g"] {
            let (from, to) = (kind_key(k, INTENT), after(k));
            assert_eq!(next_key(t, &from, &to).unwrap(), None, "{k:?}");
        }
        assert_eq!(mark(t, b"h").unwrap().ts, at(35));
        assert_eq!(
            garbage(t, b"a", None, gone, 100, 1000).unwrap().keys.len(),
            0
        );
    }

    #[test]
    fn nothing_is_read_or_written_below_the_threshold() {
        let db = db();
        let mut tx = db.begin(TxnOptions::default()).unwrap();
        let t = tx.as_mut();
        let (mut floor, mut gone, mut over) = (Mark::default(), Hybrid::ZERO, 0);
        let mine = intent_of(4, 20, Some(b"v"));
        write(t, &floor, &mut 0, b"m", &mine).unwrap();
        let mut run =
            |t: &mut dyn KvTxn, op: TxnOp| apply(t, &mut floor, &mut gone, &mut over, &op).unwrap();
        run(
            t,
            TxnOp::Collect {
                start: b"a".to_vec(),
                threshold: at(30),
                keys: Vec::new(),
                most: 1,
                records: vec![],
            },
        );
        let read = |ts| TxnOp::Read {
            key: b"k".to_vec(),
            ts: at(ts),
            limit: at(ts),
            txn: Some(1),
        };
        assert_eq!(run(t, read(29)), TxnOut::Read(Read::Uncertain(at(30))));
        assert_eq!(run(t, read(30)), TxnOut::Read(Read::Value(None, None)));
        let refresh = |from| TxnOp::Refresh {
            start: b"k".to_vec(),
            end: None,
            from: at(from),
            to: at(40),
            txn: 1,
        };
        assert_eq!(run(t, refresh(29)), TxnOut::Refreshed(false));
        assert_eq!(run(t, refresh(30)), TxnOut::Refreshed(true));
        let put = |ts| TxnOp::Write {
            key: b"w".to_vec(),
            intent: intent_of(1, ts, Some(b"v")),
        };
        assert_eq!(run(t, put(30)), TxnOut::Written(Written::TooOld(at(30))));
        assert_eq!(run(t, put(31)), TxnOut::Written(Written::Done(at(31))));
        // One written before, sent again: as it stands.
        let again = TxnOp::Write {
            key: b"m".to_vec(),
            intent: mine,
        };
        assert_eq!(run(t, again), TxnOut::Written(Written::Done(at(20))));
        let one = |ts| TxnOp::OnePhase {
            txn: 2,
            ts: at(ts),
            writes: vec![(b"o".to_vec(), Some(b"v".to_vec()))],
            above: Hybrid::ZERO,
        };
        assert_eq!(run(t, one(30)), TxnOut::OnePhase(OnePhase::TooOld(at(30))));
        assert_eq!(run(t, one(31)), TxnOut::OnePhase(OnePhase::Done));
        // The threshold never falls.
        run(
            t,
            TxnOp::Collect {
                start: b"a".to_vec(),
                threshold: at(5),
                keys: Vec::new(),
                most: 1,
                records: vec![],
            },
        );
        assert_eq!(run(t, read(29)), TxnOut::Read(Read::Uncertain(at(30))));
    }

    /// Records go once past the threshold and named, and what they told
    /// the threshold tells (gh #64).
    #[test]
    fn records_go_below_the_threshold_and_never_come_back() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let (mut gone, mut over) = (Hybrid::ZERO, 0);
        let mut run = |t: &mut dyn KvTxn, op: TxnOp| {
            apply(t, &mut Mark::default(), &mut gone, &mut over, &op).unwrap()
        };
        let rec = |txn, op| TxnOp::Record {
            anchor: b"a".to_vec(),
            txn,
            op,
        };
        let stage = |ts, rank| RecordOp::Stage {
            ts: at(ts),
            rank: at(rank),
            now: at(ts),
            writes: vec![b"a".to_vec(), b"b".to_vec()],
        };
        let commit = |ts| RecordOp::Recover {
            ts: at(ts),
            commit: true,
        };
        let push = |pusher, since| RecordOp::Push {
            pusher,
            pusher_ts: Hybrid::ZERO,
            now: at(1_000),
            expiry: 0,
            since: at(since),
        };
        let collect = |threshold, records: &[TxnId]| TxnOp::Collect {
            start: b"a".to_vec(),
            threshold: at(threshold),
            keys: vec![],
            most: 10,
            records: records.iter().map(|&x| (b"a".to_vec(), x)).collect(),
        };
        let status = |o: TxnOut| match o {
            TxnOut::Record(r) => r.map(|r| {
                assert!(r.writes.is_empty(), "an answer without them");
                (r.status.clone(), r.too_old())
            }),
            o => panic!("{o:?}"),
        };
        // Before a threshold: the form every release reads.
        run(t, rec(1, stage(10, 10)));
        run(t, rec(1, commit(10)));
        assert_eq!(
            record(t, b"a", 1).unwrap().unwrap().writes,
            [] as [Vec<u8>; 0]
        );
        run(t, collect(5, &[]));
        // From it on, a committed one keeps its writes.
        run(t, rec(2, stage(20, 12)));
        run(t, rec(2, commit(20)));
        assert_eq!(record(t, b"a", 2).unwrap().unwrap().writes.len(), 2);
        // Pushed with none there: aborted, no younger than its intent.
        run(t, rec(3, push(9, 21)));
        assert_eq!(record(t, b"a", 3).unwrap().unwrap().rank, at(21));
        run(t, rec(4, stage(22, 13)));
        run(t, rec(5, stage(40, 14)));
        run(t, rec(5, commit(40)));
        let found = |t: &dyn KvTxn, gone| {
            let g = garbage(t, b"a", None, at(gone), 10, 100).unwrap();
            g.records.iter().map(|r| r.1).collect::<Vec<_>>()
        };
        assert_eq!(found(t, 20), [2]);
        // (1's writes are not known; 5 committed later.)
        assert_eq!(found(t, 30), [2, 3, 4]);
        // 4 still stages and 5 is not past it: named, they stay.
        let out = run(t, collect(30, &[2, 3, 4, 5, 6]));
        assert_eq!(out, TxnOut::Collected(2, false));
        for (x, there) in [(1, true), (2, false), (3, false), (4, true), (5, true)] {
            assert_eq!(record(t, b"a", x).unwrap().is_some(), there, "{x}");
        }
        // 3 was aborted: its stage, late, is refused, and leaves nothing.
        assert_eq!(
            status(run(t, rec(3, stage(50, 21)))),
            Some((Status::Aborted, true))
        );
        assert!(record(t, b"a", 3).unwrap().is_none());
        // Of 2, committed, its coordinator learns that nothing is known;
        // who met an intent that is resolved by now, that it is nothing.
        assert_eq!(status(run(t, rec(2, push(2, 12)))), None);
        assert_eq!(
            status(run(t, rec(2, push(9, 12)))),
            Some((Status::Aborted, false))
        );
        assert_eq!(status(run(t, rec(2, commit(20)))), None);
        assert!(record(t, b"a", 2).unwrap().is_none());
        // One ranked later is as ever.
        assert!(matches!(
            status(run(t, rec(7, stage(50, 31)))),
            Some((Status::Staging(_), false))
        ));
    }
}
