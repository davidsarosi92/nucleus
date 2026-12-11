// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A key-value state machine over Raft, with client sessions (PLAN.md
//! §M19 R4; the thesis, §6.3).
//!
//! A client numbers its commands; the state machine keeps, per client,
//! the last number applied and its result.  A command retried — its
//! answer lost, its leader gone, sent again elsewhere — may be committed
//! twice; the second is not applied again but answered with the first's
//! result, and a command older than the last is ignored (its client has
//! moved on).  So each command takes effect at most once, between its
//! client's call and its answer: what linearizability asks of writes.
//! A client has one command out at a time, so one result each is kept.
//! The sessions live beside a range's keys in the store
//! ([`crate::range`]).

use crate::codec::{Reader, Writer};

/// A key: bytes (the store's keys of a range's span; reserved keys,
/// from `00`, are no client's).
pub type Key = Vec<u8>;
/// A value: bytes.
pub type Value = Vec<u8>;

/// What a command does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Set `key` to `value`.
    Put {
        #[allow(missing_docs)]
        key: Key,
        #[allow(missing_docs)]
        value: Value,
    },
    /// Set `key` to `to` if it holds `from` (`None`: if it holds
    /// nothing; `to` `None`: remove it); returns what it held.
    Cas {
        #[allow(missing_docs)]
        key: Key,
        #[allow(missing_docs)]
        from: Option<Value>,
        #[allow(missing_docs)]
        to: Option<Value>,
    },
    /// Remove `key`; returns what it held.
    Delete {
        #[allow(missing_docs)]
        key: Key,
    },
    /// Read `key` through the log.
    Get {
        #[allow(missing_docs)]
        key: Key,
    },
    /// Write every key of `writes` (a value, or `None`: removed), all at
    /// once — keys of one range.
    Batch {
        #[allow(missing_docs)]
        writes: Vec<(Key, Option<Value>)>,
    },
    /// A transactional command ([`crate::mvcc`], PLAN.md §M21 T2): its
    /// result a [`crate::mvcc::TxnOut`]'s bytes.
    Txn(crate::mvcc::TxnOp),
}

impl Op {
    /// Whether it may run twice, the second the same as the first to
    /// whoever asks (gh #41): a get, and every transaction's command but
    /// a one-phase commit — a read, a refresh (its read marks raised
    /// again), an intent resolved or looked for, an intent written (the
    /// transaction's own, written again: the same value, at its timestamp
    /// or above, as any write can be pushed), a record begun, staged,
    /// ended, recovered or pushed (each leaves a record it already
    /// changed as it is).  Run in either order — the first may land after
    /// the second, by a slow link or a deposed leader's entry committed
    /// late — each leaves what the other would: an intent written late
    /// over a version its transaction committed is refused as too old; a
    /// record staged late below where it was staged again, or once ended,
    /// is left as it is.  (A one-phase commit run twice finds its own
    /// versions and answers it failed; a put, delete, compare-and-set or
    /// batch changes what the second meets.)
    pub fn repeatable(&self) -> bool {
        match self {
            Op::Get { .. } => true,
            Op::Txn(t) => !matches!(t, crate::mvcc::TxnOp::OnePhase { .. }),
            _ => false,
        }
    }

    /// The keys it touches.
    pub fn keys(&self) -> Vec<&[u8]> {
        match self {
            Op::Put { key, .. } | Op::Cas { key, .. } | Op::Delete { key } | Op::Get { key } => {
                vec![key]
            }
            Op::Batch { writes } => writes.iter().map(|(k, _)| k.as_slice()).collect(),
            Op::Txn(op) => op.keys(),
        }
    }

    /// Where a span it reads ends (`Some(None)`: at the last key), if it
    /// reads one: within the range of its keys.
    pub fn end(&self) -> Option<Option<&[u8]>> {
        match self {
            Op::Txn(op) => op.end(),
            _ => None,
        }
    }
}

/// A client's command: its `seq`-th.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The client.
    pub client: u64,
    /// Its number among the client's commands, from 1.
    pub seq: u64,
    /// What it does.
    pub op: Op,
}

/// A command's encoding starts with this (other commands of the log
/// are not the store's).
const MAGIC: u8 = 0xB7;

fn put_value(w: &mut Writer, v: Option<&Value>) {
    match v {
        Some(v) => {
            w.u8(1);
            w.bytes(v);
        }
        None => w.u8(0),
    }
}

fn get_value(r: &mut Reader<'_>) -> Option<Option<Value>> {
    match r.u8()? {
        0 => Some(None),
        1 => Some(Some(r.bytes()?.to_vec())),
        _ => None,
    }
}

impl Command {
    /// As an entry's command.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(MAGIC);
        w.u64(self.client);
        w.u64(self.seq);
        match &self.op {
            Op::Put { key, value } => {
                w.u8(1);
                w.bytes(key);
                w.bytes(value);
            }
            Op::Cas { key, from, to } => {
                w.u8(2);
                w.bytes(key);
                put_value(&mut w, from.as_ref());
                put_value(&mut w, to.as_ref());
            }
            Op::Get { key } => {
                w.u8(3);
                w.bytes(key);
            }
            Op::Delete { key } => {
                w.u8(4);
                w.bytes(key);
            }
            Op::Batch { writes } => {
                w.u8(5);
                w.u32(u32::try_from(writes.len()).expect("fewer"));
                for (k, v) in writes {
                    w.bytes(k);
                    put_value(&mut w, v.as_ref());
                }
            }
            Op::Txn(op) => {
                w.u8(6);
                op.encode(&mut w);
            }
        }
        w.0
    }

    /// From an entry's command; `None` if it is not one.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.u8()? != MAGIC {
            return None;
        }
        let client = r.u64()?;
        let seq = r.u64()?;
        let op = match r.u8()? {
            1 => Op::Put {
                key: r.bytes()?.to_vec(),
                value: r.bytes()?.to_vec(),
            },
            2 => Op::Cas {
                key: r.bytes()?.to_vec(),
                from: get_value(&mut r)?,
                to: get_value(&mut r)?,
            },
            3 => Op::Get {
                key: r.bytes()?.to_vec(),
            },
            4 => Op::Delete {
                key: r.bytes()?.to_vec(),
            },
            5 => {
                let n = r.u32()?;
                let mut writes = Vec::new();
                for _ in 0..n {
                    writes.push((r.bytes()?.to_vec(), get_value(&mut r)?));
                }
                Op::Batch { writes }
            }
            6 => Op::Txn(crate::mvcc::TxnOp::decode(&mut r)?),
            _ => return None,
        };
        r.done().then_some(Self { client, seq, op })
    }

    /// Encoded `Out`, as a session keeps it.
    pub(crate) fn encode_out(w: &mut Writer, out: &Out) {
        put_value(w, out.as_ref());
    }

    /// An `Out` decoded.
    pub(crate) fn decode_out(r: &mut Reader<'_>) -> Option<Out> {
        get_value(r)
    }
}

/// A command's result: for a `Get`, the value; for a `Cas` or a
/// `Delete`, what the key held before; for a `Put` or a `Batch`,
/// `None`.
pub type Out = Option<Value>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip() {
        for op in [
            Op::Put {
                key: b"k".to_vec(),
                value: Vec::new(),
            },
            Op::Cas {
                key: vec![1, 2],
                from: None,
                to: Some(b"v".to_vec()),
            },
            Op::Cas {
                key: vec![1, 2],
                from: Some(Vec::new()),
                to: None,
            },
            Op::Get { key: Vec::new() },
            Op::Delete { key: vec![0xff] },
            Op::Batch {
                writes: vec![(b"a".to_vec(), Some(b"1".to_vec())), (b"b".to_vec(), None)],
            },
            Op::Batch { writes: Vec::new() },
        ] {
            let c = Command {
                client: 7,
                seq: 9,
                op,
            };
            assert_eq!(Command::decode(&c.encode()), Some(c.clone()));
            let mut b = c.encode();
            b.push(0);
            assert_eq!(Command::decode(&b), None, "trailing bytes");
        }
    }
}
