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

/// A key.
pub type Key = u64;
/// A value.
pub type Value = u64;

/// What a command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Set `key` to `value`.
    Put {
        #[allow(missing_docs)]
        key: Key,
        #[allow(missing_docs)]
        value: Value,
    },
    /// Set `key` to `to` if it holds `from`; returns what it held.
    Cas {
        #[allow(missing_docs)]
        key: Key,
        #[allow(missing_docs)]
        from: Value,
        #[allow(missing_docs)]
        to: Value,
    },
    /// Read `key` through the log.
    Get {
        #[allow(missing_docs)]
        key: Key,
    },
}

impl Op {
    /// The key it touches.
    pub fn key(&self) -> Key {
        match *self {
            Op::Put { key, .. } | Op::Cas { key, .. } | Op::Get { key } => key,
        }
    }
}

/// A client's command: its `seq`-th.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

impl Command {
    /// As an entry's command.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(MAGIC);
        w.u64(self.client);
        w.u64(self.seq);
        match self.op {
            Op::Put { key, value } => {
                w.u8(1);
                w.u64(key);
                w.u64(value);
            }
            Op::Cas { key, from, to } => {
                w.u8(2);
                w.u64(key);
                w.u64(from);
                w.u64(to);
            }
            Op::Get { key } => {
                w.u8(3);
                w.u64(key);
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
                key: r.u64()?,
                value: r.u64()?,
            },
            2 => Op::Cas {
                key: r.u64()?,
                from: r.u64()?,
                to: r.u64()?,
            },
            3 => Op::Get { key: r.u64()? },
            _ => return None,
        };
        r.done().then_some(Self { client, seq, op })
    }
}

/// A command's result: for a `Get`, the value; for a `Cas`, what the key
/// held before; for a `Put`, `None`.
pub type Out = Option<Value>;
