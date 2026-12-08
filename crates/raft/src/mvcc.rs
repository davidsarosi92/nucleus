// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Versions, intents and transaction records on ranges (PLAN.md §M21
//! T2, D29).
//!
//! A range's plain keys hold one value each (§M19's key-value store, the
//! driver's records).  A transaction's keys are kept apart, under
//! [`MVCC`] (`00 25`, below every range's span, as the ranges' local
//! keys are): for each client key `k`, its **versions** — the value as of
//! each commit timestamp, newest first — and at most one **intent**: a
//! provisional value written by a transaction not yet resolved, naming
//! it, its timestamp and its record's key (CockroachDB's write intents).
//! A transaction's **record** — pending, committed or aborted — lives
//! beside its *anchor* key (the first it wrote), so it moves with that
//! key's range through splits and merges.
//!
//! Keys are laid out so one range's are one span:
//! `00 25 · esc(k) · 00 01 · kind · …`, `esc` writing a `00` byte as
//! `00 ff` (order-preserving and prefix-free — the memcomparable
//! encoding of MySQL's and FoundationDB's tuple layer), kind `00` the
//! intent, `01` a version (`!ts`, so newest first), `02` a record.  Keys
//! `[a, b)` are then `[00 25 · body(a), 00 25 · body(b))` ([`span`]).
//!
//! Nothing here is replicated by itself: the range's state machine
//! applies these as its log's commands, so every member holds the same.

use std::ops::Bound;

use nucleus_kv::{KvTxn, Result};

use crate::codec::{Reader, Writer};
use crate::time::Hybrid;

/// The keyspace of versions, intents and records.
pub const MVCC: &[u8] = &[0x00, 0x25];
const MVCC_END: &[u8] = &[0x00, 0x26];

const INTENT: u8 = 0x00;
const VERSION: u8 = 0x01;
const RECORD: u8 = 0x02;

/// A transaction's id (random, 128 bits).
pub type TxnId = u128;

/// `k` escaped, without its terminator: `00` as `00 ff`.
fn body(k: &[u8], out: &mut Vec<u8>) {
    for &b in k {
        out.push(b);
        if b == 0 {
            out.push(0xff);
        }
    }
}

/// `00 25 · esc(k) · 00 01`: where key `k`'s entries start.
fn head(k: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MVCC.len() + k.len() + 12);
    out.extend_from_slice(MVCC);
    body(k, &mut out);
    out.extend_from_slice(&[0x00, 0x01]);
    out
}

fn intent_key(k: &[u8]) -> Vec<u8> {
    let mut out = head(k);
    out.push(INTENT);
    out
}

fn version_key(k: &[u8], ts: Hybrid) -> Vec<u8> {
    let mut out = head(k);
    out.push(VERSION);
    out.extend_from_slice(&(!ts.raw()).to_be_bytes());
    out
}

fn record_key(anchor: &[u8], txn: TxnId) -> Vec<u8> {
    let mut out = head(anchor);
    out.push(RECORD);
    out.extend_from_slice(&txn.to_be_bytes());
    out
}

/// The client key an entry's key is of, and what follows its head.
fn split_key(stored: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let rest = stored.strip_prefix(MVCC)?;
    let mut k = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        match (rest[i], rest.get(i + 1)) {
            (0, Some(0xff)) => {
                k.push(0);
                i += 2;
            }
            (0, Some(0x01)) => return Some((k, &rest[i + 2..])),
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

impl Intent {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        w.bytes(&self.txn.to_be_bytes());
        w.u64(self.ts.raw());
        w.bytes(&self.anchor);
        value(&mut w, self.value.as_deref());
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let i = Self {
            txn: TxnId::from_be_bytes(r.bytes()?.try_into().ok()?),
            ts: Hybrid::from_raw(r.u64()?),
            anchor: r.bytes()?.to_vec(),
            value: read_value(&mut r)?,
        };
        r.done().then_some(i)
    }

    pub(crate) fn write(&self, w: &mut Writer) {
        w.bytes(&self.encode());
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        Self::decode(r.bytes()?)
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

/// A transaction's state, as its record holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Running: its intents are not yet values.
    Pending,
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
    /// Its timestamp: its commit's, once committed.
    pub ts: Hybrid,
    /// When its coordinator last said it is alive (T4 aborts one silent
    /// too long).
    pub heartbeat: Hybrid,
}

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        w.u8(match self.status {
            Status::Pending => 0,
            Status::Committed => 1,
            Status::Aborted => 2,
        });
        w.u64(self.ts.raw());
        w.u64(self.heartbeat.raw());
        w.0
    }

    fn decode(v: &[u8]) -> Option<Self> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let status = match r.u8()? {
            0 => Status::Pending,
            1 => Status::Committed,
            2 => Status::Aborted,
            _ => return None,
        };
        let rec = Self {
            status,
            ts: Hybrid::from_raw(r.u64()?),
            heartbeat: Hybrid::from_raw(r.u64()?),
        };
        r.done().then_some(rec)
    }

    pub(crate) fn write(&self, w: &mut Writer) {
        w.bytes(&self.encode());
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        Self::decode(r.bytes()?)
    }
}

fn corrupt(what: &str) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(format!("a range's {what} unreadable").into())
}

/// Key `k`'s intent, if it has one.
pub fn intent(t: &dyn KvTxn, k: &[u8]) -> Result<Option<Intent>> {
    t.get(&intent_key(k))?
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
    let mut to = head(k);
    to.push(VERSION + 1);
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

fn put_version(t: &mut dyn KvTxn, k: &[u8], ts: Hybrid, v: Option<&[u8]>) -> Result<()> {
    let mut w = Writer::default();
    value(&mut w, v);
    t.put(&version_key(k, ts), &w.0)
}

/// What a read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    /// The value as of the read's timestamp (`None`: none), and the
    /// version's timestamp (`None`: the reader's own intent, or nothing).
    Value(Option<Vec<u8>>, Option<Hybrid>),
    /// Another transaction's intent at or below the read's timestamp:
    /// its outcome decides what the read sees.
    Locked(Intent),
}

/// Key `k` read at `ts` by transaction `txn` (if it is one): its own
/// intent's value, or the newest version at or below `ts` — unless
/// another's intent at or below `ts` is in the way.
pub fn read(t: &dyn KvTxn, k: &[u8], ts: Hybrid, txn: Option<TxnId>) -> Result<Read> {
    if let Some(i) = intent(t, k)? {
        if Some(i.txn) == txn {
            return Ok(Read::Value(i.value, None));
        }
        if i.ts <= ts {
            return Ok(Read::Locked(i));
        }
    }
    Ok(match version_at(t, k, ts)? {
        Some((at, v)) => Read::Value(v, Some(at)),
        None => Read::Value(None, None),
    })
}

/// What an intent's write came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// Written (or rewritten: the transaction's own, again).
    Done,
    /// Another transaction's intent is there.
    Locked(Intent),
    /// A version at or above the write's timestamp is there: the
    /// transaction must move above it (CockroachDB's write-too-old).
    TooOld(Hybrid),
}

/// Intent `i` written on its key `k`.
pub fn write(t: &mut dyn KvTxn, k: &[u8], i: &Intent) -> Result<Written> {
    if let Some(old) = intent(t, k)?
        && old.txn != i.txn
    {
        return Ok(Written::Locked(old));
    }
    if let Some(n) = newest(t, k)?
        && n >= i.ts
    {
        return Ok(Written::TooOld(n));
    }
    t.put(&intent_key(k), &i.encode())?;
    Ok(Written::Done)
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
        put_version(t, k, ts, i.value.as_deref())?;
    }
    t.delete(&intent_key(k))?;
    Ok(true)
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
pub fn entries(t: &dyn KvTxn, start: &[u8], end: Option<&[u8]>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let (s, e) = span(start, end);
    t.scan(Bound::Included(&s), Bound::Excluded(&e))?.collect()
}

/// The client key an entry's stored key is of (`None`: not an entry).
pub fn key_of(stored: &[u8]) -> Option<Vec<u8>> {
    split_key(stored).map(|(k, _)| k)
}

/// A change to a transaction's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOp {
    /// Made pending at `ts`, if it is not there (else left as it is).
    Begin {
        #[allow(missing_docs)]
        ts: Hybrid,
    },
    /// Its coordinator alive at `now` (a pending record only).
    Heartbeat {
        #[allow(missing_docs)]
        now: Hybrid,
    },
    /// Ended: committed or aborted (a pending record, or none — an
    /// abort of one never begun leaves an aborted record, so a late
    /// begin finds it).  An ended record is left as it is.
    End {
        #[allow(missing_docs)]
        outcome: Outcome,
    },
    /// Read only.
    Get,
}

/// A transactional command on a range (PLAN.md §M21 T2): on one key, or
/// on a transaction's record beside its anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOp {
    /// Intent written ([`write`]).
    Write {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        intent: Intent,
    },
    /// Key read at `ts` by `txn` ([`read`]).
    Read {
        #[allow(missing_docs)]
        key: Vec<u8>,
        #[allow(missing_docs)]
        ts: Hybrid,
        #[allow(missing_docs)]
        txn: Option<TxnId>,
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
    /// `txn`'s record beside `anchor` changed.
    Record {
        #[allow(missing_docs)]
        anchor: Vec<u8>,
        #[allow(missing_docs)]
        txn: TxnId,
        #[allow(missing_docs)]
        op: RecordOp,
    },
}

/// A [`TxnOp`]'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOut {
    #[allow(missing_docs)]
    Written(Written),
    #[allow(missing_docs)]
    Read(Read),
    /// Whether the intent was there.
    Resolved(bool),
    /// The record as it is after the change (`None`: none).
    Record(Option<Record>),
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

fn ts_opt(w: &mut Writer, t: Option<Hybrid>) {
    // (A timestamp is never 0.)
    w.u64(t.map_or(0, Hybrid::raw));
}

fn read_ts_opt(r: &mut Reader<'_>) -> Option<Option<Hybrid>> {
    let v = r.u64()?;
    Some((v != 0).then(|| Hybrid::from_raw(v)))
}

impl TxnOp {
    /// The key it is on (the anchor, for a record's).
    pub fn key(&self) -> &[u8] {
        match self {
            TxnOp::Write { key, .. } | TxnOp::Read { key, .. } | TxnOp::Resolve { key, .. } => key,
            TxnOp::Record { anchor, .. } => anchor,
        }
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            TxnOp::Write { key, intent } => {
                w.u8(1);
                w.bytes(key);
                intent.write(w);
            }
            TxnOp::Read { key, ts, txn } => {
                w.u8(2);
                w.bytes(key);
                w.u64(ts.raw());
                match txn {
                    None => w.u8(0),
                    Some(id) => {
                        w.u8(1);
                        w.bytes(&id.to_be_bytes());
                    }
                }
            }
            TxnOp::Resolve {
                key,
                txn,
                outcome: o,
            } => {
                w.u8(3);
                w.bytes(key);
                w.bytes(&txn.to_be_bytes());
                outcome(w, *o);
            }
            TxnOp::Record { anchor, txn, op } => {
                w.u8(4);
                w.bytes(anchor);
                w.bytes(&txn.to_be_bytes());
                match op {
                    RecordOp::Begin { ts } => {
                        w.u8(1);
                        w.u64(ts.raw());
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
                }
            }
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Option<Self> {
        let id = |r: &mut Reader<'_>| -> Option<TxnId> {
            Some(TxnId::from_be_bytes(r.bytes()?.try_into().ok()?))
        };
        Some(match r.u8()? {
            1 => TxnOp::Write {
                key: r.bytes()?.to_vec(),
                intent: Intent::read(r)?,
            },
            2 => TxnOp::Read {
                key: r.bytes()?.to_vec(),
                ts: Hybrid::from_raw(r.u64()?),
                txn: match r.u8()? {
                    0 => None,
                    1 => Some(id(r)?),
                    _ => return None,
                },
            },
            3 => TxnOp::Resolve {
                key: r.bytes()?.to_vec(),
                txn: id(r)?,
                outcome: read_outcome(r)?,
            },
            4 => TxnOp::Record {
                anchor: r.bytes()?.to_vec(),
                txn: id(r)?,
                op: match r.u8()? {
                    1 => RecordOp::Begin {
                        ts: Hybrid::from_raw(r.u64()?),
                    },
                    2 => RecordOp::Heartbeat {
                        now: Hybrid::from_raw(r.u64()?),
                    },
                    3 => RecordOp::End {
                        outcome: read_outcome(r)?,
                    },
                    4 => RecordOp::Get,
                    _ => return None,
                },
            },
            _ => return None,
        })
    }
}

impl TxnOut {
    /// As a command's result's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            TxnOut::Written(x) => {
                w.u8(1);
                match x {
                    Written::Done => w.u8(0),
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
                match x {
                    Read::Value(v, at) => {
                        w.u8(0);
                        value(&mut w, v.as_deref());
                        ts_opt(&mut w, *at);
                    }
                    Read::Locked(i) => {
                        w.u8(1);
                        i.write(&mut w);
                    }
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
        }
        w.0
    }

    /// From a command's result's bytes.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Reader::new(b);
        let out = match r.u8()? {
            1 => TxnOut::Written(match r.u8()? {
                0 => Written::Done,
                1 => Written::Locked(Intent::read(&mut r)?),
                2 => Written::TooOld(Hybrid::from_raw(r.u64()?)),
                _ => return None,
            }),
            2 => TxnOut::Read(match r.u8()? {
                0 => Read::Value(read_value(&mut r)?, read_ts_opt(&mut r)?),
                1 => Read::Locked(Intent::read(&mut r)?),
                _ => return None,
            }),
            3 => TxnOut::Resolved(match r.u8()? {
                0 => false,
                1 => true,
                _ => return None,
            }),
            4 => TxnOut::Record(match r.u8()? {
                0 => None,
                1 => Some(Record::read(&mut r)?),
                _ => return None,
            }),
            _ => return None,
        };
        r.done().then_some(out)
    }
}

/// `op` applied to a range's keys (its state machine's turn).
pub fn apply(t: &mut dyn KvTxn, op: &TxnOp) -> Result<TxnOut> {
    Ok(match op {
        TxnOp::Write { key, intent } => TxnOut::Written(write(t, key, intent)?),
        TxnOp::Read { key, ts, txn } => TxnOut::Read(read(t, key, *ts, *txn)?),
        TxnOp::Resolve { key, txn, outcome } => TxnOut::Resolved(resolve(t, key, *txn, *outcome)?),
        TxnOp::Record { anchor, txn, op } => {
            let now = record(t, anchor, *txn)?;
            let next = match (op, &now) {
                (RecordOp::Get, _) => now.clone(),
                (RecordOp::Begin { ts }, None) => Some(Record {
                    status: Status::Pending,
                    ts: *ts,
                    heartbeat: *ts,
                }),
                (RecordOp::Heartbeat { now: hb }, Some(r)) if r.status == Status::Pending => {
                    Some(Record {
                        heartbeat: r.heartbeat.max(*hb),
                        ..r.clone()
                    })
                }
                (RecordOp::End { outcome }, None) => Some(ended(None, *outcome)),
                (RecordOp::End { outcome }, Some(r)) if r.status == Status::Pending => {
                    Some(ended(Some(r), *outcome))
                }
                _ => now.clone(),
            };
            if next != now
                && let Some(r) = &next
            {
                set_record(t, anchor, *txn, r)?;
            }
            TxnOut::Record(next)
        }
    })
}

fn ended(was: Option<&Record>, outcome: Outcome) -> Record {
    let (ts, heartbeat) = was.map_or((Hybrid::ZERO, Hybrid::ZERO), |r| (r.ts, r.heartbeat));
    match outcome {
        Outcome::Commit(at) => Record {
            status: Status::Committed,
            ts: at,
            heartbeat,
        },
        Outcome::Abort => Record {
            status: Status::Aborted,
            ts,
            heartbeat,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_kv::{Database, Kv as _, Options, TxnOptions};

    fn db() -> Database {
        Database::open_in_memory(Options::in_memory()).unwrap()
    }

    fn intent_of(txn: TxnId, ts: u64, v: Option<&[u8]>) -> Intent {
        Intent {
            txn,
            ts: Hybrid::at(ts),
            anchor: b"a".to_vec(),
            value: v.map(<[u8]>::to_vec),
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
            assert!(head(w[0]) < head(w[1]), "{:?} {:?}", w[0], w[1]);
            // Every entry of the smaller below the larger's span.
            let mut last = version_key(w[0], Hybrid::ZERO);
            last.extend_from_slice(&[0xff; 4]);
            assert!(last < span(w[1], None).0);
            // In [w0, w1)'s span; not in [w1, …)'s.
            let (s, e) = span(w[0], Some(w[1]));
            for k in [
                intent_key(w[0]),
                version_key(w[0], Hybrid::at(5)),
                record_key(w[0], 9),
            ] {
                assert!(s <= k && k < e, "{:?}", w[0]);
            }
            assert!(intent_key(w[1]) >= e);
        }
        for k in keys {
            assert_eq!(key_of(&version_key(k, Hybrid::at(3))), Some(k.to_vec()));
            assert_eq!(key_of(&record_key(k, 3)), Some(k.to_vec()));
        }
        assert!(span(b"\xff\xff", None).1.as_slice() > intent_key(b"\xff\xff\xff").as_slice());
    }

    #[test]
    fn intents_versions_and_their_resolution() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let k = b"k";
        assert_eq!(
            read(t, k, Hybrid::at(10), None).unwrap(),
            Read::Value(None, None)
        );
        // Transaction 1 writes at 10; others reading at or above it are
        // held, below it see nothing; it sees its own.
        assert_eq!(
            write(t, k, &intent_of(1, 10, Some(b"one"))).unwrap(),
            Written::Done
        );
        assert!(
            matches!(read(t, k, Hybrid::at(10), Some(2)).unwrap(), Read::Locked(i) if i.txn == 1)
        );
        assert_eq!(
            read(t, k, Hybrid::at(9), None).unwrap(),
            Read::Value(None, None)
        );
        assert_eq!(
            read(t, k, Hybrid::at(1), Some(1)).unwrap(),
            Read::Value(Some(b"one".to_vec()), None)
        );
        // Another's write is held; its own rewrites.
        assert!(
            matches!(write(t, k, &intent_of(2, 20, Some(b"two"))).unwrap(), Written::Locked(i) if i.txn == 1)
        );
        assert_eq!(
            write(t, k, &intent_of(1, 12, Some(b"uno"))).unwrap(),
            Written::Done
        );
        // Committed at 15: a version at 15.
        assert!(resolve(t, k, 1, Outcome::Commit(Hybrid::at(15))).unwrap());
        assert!(
            !resolve(t, k, 1, Outcome::Commit(Hybrid::at(15))).unwrap(),
            "once"
        );
        assert_eq!(
            read(t, k, Hybrid::at(14), None).unwrap(),
            Read::Value(None, None)
        );
        assert_eq!(
            read(t, k, Hybrid::at(15), None).unwrap(),
            Read::Value(Some(b"uno".to_vec()), Some(Hybrid::at(15)))
        );
        // A write at or below the newest version: too old.
        assert_eq!(
            write(t, k, &intent_of(2, 15, Some(b"two"))).unwrap(),
            Written::TooOld(Hybrid::at(15))
        );
        // A delete committed at 30, a write aborted: versions newest
        // first.
        assert_eq!(write(t, k, &intent_of(3, 30, None)).unwrap(), Written::Done);
        assert!(resolve(t, k, 3, Outcome::Commit(Hybrid::at(30))).unwrap());
        assert_eq!(
            write(t, k, &intent_of(4, 40, Some(b"four"))).unwrap(),
            Written::Done
        );
        assert!(resolve(t, k, 4, Outcome::Abort).unwrap());
        assert_eq!(
            read(t, k, Hybrid::at(50), None).unwrap(),
            Read::Value(None, Some(Hybrid::at(30)))
        );
        assert_eq!(
            read(t, k, Hybrid::at(29), None).unwrap(),
            Read::Value(Some(b"uno".to_vec()), Some(Hybrid::at(15)))
        );
        assert_eq!(newest(t, k).unwrap(), Some(Hybrid::at(30)));
        // A neighbour key's versions never seen through `k`.
        assert_eq!(
            write(t, b"k\x00", &intent_of(5, 5, Some(b"x"))).unwrap(),
            Written::Done
        );
        assert!(resolve(t, b"k\x00", 5, Outcome::Commit(Hybrid::at(60))).unwrap());
        assert_eq!(newest(t, k).unwrap(), Some(Hybrid::at(30)));
        assert_eq!(entries(t, b"k", Some(b"k\x00")).unwrap().len(), 2);
    }

    #[test]
    fn records_round_trip() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        assert_eq!(record(t, b"a", 7).unwrap(), None);
        for status in [Status::Pending, Status::Committed, Status::Aborted] {
            let r = Record {
                status,
                ts: Hybrid::new(5, 2),
                heartbeat: Hybrid::at(6),
            };
            set_record(t, b"a", 7, &r).unwrap();
            assert_eq!(record(t, b"a", 7).unwrap(), Some(r));
        }
        let i = intent_of(u128::MAX, 3, None);
        assert_eq!(Intent::decode(&i.encode()), Some(i));
    }

    #[test]
    fn records_change_only_while_pending() {
        let db = db();
        let mut t = db.begin(TxnOptions::default()).unwrap();
        let t = t.as_mut();
        let rec = |op| TxnOp::Record {
            anchor: b"a".to_vec(),
            txn: 9,
            op,
        };
        let status = |out: TxnOut| match out {
            TxnOut::Record(r) => r.map(|r| (r.status, r.ts)),
            o => panic!("{o:?}"),
        };
        let b = rec(RecordOp::Begin { ts: Hybrid::at(5) });
        assert_eq!(
            status(apply(t, &b).unwrap()),
            Some((Status::Pending, Hybrid::at(5)))
        );
        apply(t, &rec(RecordOp::Heartbeat { now: Hybrid::at(8) })).unwrap();
        let commit = rec(RecordOp::End {
            outcome: Outcome::Commit(Hybrid::at(9)),
        });
        assert_eq!(
            status(apply(t, &commit).unwrap()),
            Some((Status::Committed, Hybrid::at(9)))
        );
        // Ended: an abort, a begin again, change nothing.
        let abort = rec(RecordOp::End {
            outcome: Outcome::Abort,
        });
        assert_eq!(
            status(apply(t, &abort).unwrap()),
            Some((Status::Committed, Hybrid::at(9)))
        );
        assert_eq!(
            status(apply(t, &b).unwrap()),
            Some((Status::Committed, Hybrid::at(9)))
        );
        // Aborted before it began: a late begin finds it aborted.
        let other = |op| TxnOp::Record {
            anchor: b"a".to_vec(),
            txn: 10,
            op,
        };
        apply(
            t,
            &other(RecordOp::End {
                outcome: Outcome::Abort,
            }),
        )
        .unwrap();
        assert_eq!(
            status(apply(t, &other(RecordOp::Begin { ts: Hybrid::at(1) })).unwrap()).map(|s| s.0),
            Some(Status::Aborted)
        );
    }

    #[test]
    fn ops_and_outs_round_trip() {
        let i = intent_of(3, 4, Some(b"v"));
        for op in [
            TxnOp::Write {
                key: b"k".to_vec(),
                intent: i.clone(),
            },
            TxnOp::Read {
                key: b"k".to_vec(),
                ts: Hybrid::at(4),
                txn: None,
            },
            TxnOp::Read {
                key: Vec::new(),
                ts: Hybrid::at(4),
                txn: Some(7),
            },
            TxnOp::Resolve {
                key: b"k".to_vec(),
                txn: 3,
                outcome: Outcome::Commit(Hybrid::at(6)),
            },
            TxnOp::Resolve {
                key: b"k".to_vec(),
                txn: 3,
                outcome: Outcome::Abort,
            },
            TxnOp::Record {
                anchor: b"a".to_vec(),
                txn: 3,
                op: RecordOp::Begin { ts: Hybrid::at(1) },
            },
            TxnOp::Record {
                anchor: b"a".to_vec(),
                txn: 3,
                op: RecordOp::Heartbeat { now: Hybrid::at(2) },
            },
            TxnOp::Record {
                anchor: b"a".to_vec(),
                txn: 3,
                op: RecordOp::End {
                    outcome: Outcome::Abort,
                },
            },
            TxnOp::Record {
                anchor: b"a".to_vec(),
                txn: 3,
                op: RecordOp::Get,
            },
        ] {
            let mut w = Writer::default();
            op.encode(&mut w);
            let mut r = Reader::new(&w.0);
            assert_eq!(TxnOp::decode(&mut r), Some(op));
            assert!(r.done());
        }
        for out in [
            TxnOut::Written(Written::Done),
            TxnOut::Written(Written::Locked(i.clone())),
            TxnOut::Written(Written::TooOld(Hybrid::at(3))),
            TxnOut::Read(Read::Value(None, None)),
            TxnOut::Read(Read::Value(Some(Vec::new()), Some(Hybrid::at(2)))),
            TxnOut::Read(Read::Locked(i)),
            TxnOut::Resolved(true),
            TxnOut::Record(None),
            TxnOut::Record(Some(Record {
                status: Status::Aborted,
                ts: Hybrid::at(1),
                heartbeat: Hybrid::at(2),
            })),
        ] {
            assert_eq!(TxnOut::decode(&out.encode()), Some(out));
        }
    }
}
