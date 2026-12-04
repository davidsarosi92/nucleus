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

use std::collections::BTreeMap;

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

/// The state machine: the keys, and each client's session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kv {
    map: BTreeMap<Key, Value>,
    /// Per client: the last command applied, and its result.
    sessions: BTreeMap<u64, (u64, Out)>,
}

impl Kv {
    /// `c` applied: its result, or `None` if it is older than its
    /// client's last (not applied, nobody waits for it).  A command
    /// applied before is answered as it was, not applied again.
    pub fn apply(&mut self, c: &Command) -> Option<Out> {
        if let Some(&(seq, out)) = self.sessions.get(&c.client) {
            if c.seq < seq {
                return None;
            }
            if c.seq == seq {
                return Some(out);
            }
        }
        let out = match c.op {
            Op::Put { key, value } => {
                self.map.insert(key, value);
                None
            }
            Op::Cas { key, from, to } => {
                let was = self.map.get(&key).copied();
                if was == Some(from) {
                    self.map.insert(key, to);
                }
                was
            }
            Op::Get { key } => self.map.get(&key).copied(),
        };
        self.sessions.insert(c.client, (c.seq, out));
        Some(out)
    }

    /// The value of `key`.
    pub fn get(&self, key: Key) -> Option<Value> {
        self.map.get(&key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_retried_takes_effect_once() {
        let mut kv = Kv::default();
        let put = |seq, value| Command {
            client: 7,
            seq,
            op: Op::Put { key: 1, value },
        };
        let cas = Command {
            client: 7,
            seq: 2,
            op: Op::Cas {
                key: 1,
                from: 10,
                to: 11,
            },
        };
        assert_eq!(kv.apply(&put(1, 10)), Some(None));
        assert_eq!(kv.apply(&cas), Some(Some(10)));
        // Another client's write between: the retry of 2 is answered as
        // before and does not swap again.
        let other = Command {
            client: 8,
            seq: 1,
            op: Op::Put { key: 1, value: 10 },
        };
        assert_eq!(kv.apply(&other), Some(None));
        assert_eq!(kv.apply(&cas), Some(Some(10)));
        assert_eq!(kv.get(1), Some(10));
        // An older command arriving late is not applied.
        assert_eq!(kv.apply(&put(1, 99)), None);
        assert_eq!(kv.get(1), Some(10));
        for c in [put(3, 5), cas, other] {
            assert_eq!(Command::decode(&c.encode()), Some(c));
        }
        assert_eq!(Command::decode(&5u64.to_be_bytes()), None);
    }
}
