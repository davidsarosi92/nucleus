// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What nodes send each other, as bytes (PLAN.md §M20 C4): a round's
//! [`Packet`] of Raft messages, or a [`Control`] message to or from the
//! driver.  A server carries these frames over its connections to the
//! other servers; the simulator passes them as values.
//!
//! A frame is `[tag u8][from u64][to u64][stamp u64][body]`, the body as
//! the log store encodes entries, memberships and snapshots — fixed-width,
//! little-endian, lengths before bytes.  The stamp is the sender's hybrid
//! logical clock when it sent it ([`crate::time::Hlc`], PLAN.md §M21 T1;
//! 0: none), which the receiver's clock moves past.  Nothing here trusts its input: a
//! frame that does not decode whole is `None`.

use crate::codec::{Reader, Writer};
use crate::driver::{
    Ack, Control, DirRange, Directory, Heartbeat, NodeBuild, NodeRecord, Report, decode_change,
    encode_change,
};
use crate::multi::{Packet, Quiesce};
use crate::range::Descriptor;
use crate::time::{Hybrid, Source};
use crate::{Body, Message, NodeId};

/// What travels between two nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A round's Raft messages.
    Raft(Packet),
    /// A control message.
    Control {
        #[allow(missing_docs)]
        from: NodeId,
        #[allow(missing_docs)]
        to: NodeId,
        #[allow(missing_docs)]
        msg: Control,
    },
}

const RAFT: u8 = 1;
const CONTROL: u8 = 2;

impl Frame {
    /// From where, to where.
    pub fn ends(&self) -> (NodeId, NodeId) {
        match self {
            Frame::Raft(p) => (p.from, p.to),
            Frame::Control { from, to, .. } => (*from, *to),
        }
    }

    /// As bytes, unstamped.
    pub fn encode(&self) -> Vec<u8> {
        self.encode_at(0)
    }

    /// As bytes, stamped by its sender's clock (`stamp`, a
    /// [`Hybrid::raw`]).
    pub fn encode_at(&self, stamp: u64) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Frame::Raft(p) => {
                w.u8(RAFT);
                w.u64(p.from);
                w.u64(p.to);
                w.u64(stamp);
                w.u32(len(p.msgs.len()));
                for (g, m) in &p.msgs {
                    w.u64(*g);
                    message(&mut w, m);
                }
                w.u32(len(p.quiet.len()));
                for q in &p.quiet {
                    w.u64(q.group);
                    w.u64(q.term);
                    w.u64(q.commit);
                }
            }
            Frame::Control { from, to, msg } => {
                w.u8(CONTROL);
                w.u64(*from);
                w.u64(*to);
                w.u64(stamp);
                control(&mut w, msg);
            }
        }
        w.0
    }

    /// From bytes; `None` unless they are one frame, whole.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        Self::decode_at(bytes).map(|f| f.0)
    }

    /// From bytes, with its stamp; `None` unless they are one frame,
    /// whole.
    pub fn decode_at(bytes: &[u8]) -> Option<(Self, u64)> {
        let mut r = Reader::new(bytes);
        let tag = r.u8()?;
        let (from, to, stamp) = (r.u64()?, r.u64()?, r.u64()?);
        let f = match tag {
            RAFT => {
                let mut msgs = Vec::new();
                for _ in 0..r.u32()? {
                    let g = r.u64()?;
                    msgs.push((g, read_message(&mut r)?));
                }
                let mut quiet = Vec::new();
                for _ in 0..r.u32()? {
                    quiet.push(Quiesce {
                        group: r.u64()?,
                        term: r.u64()?,
                        commit: r.u64()?,
                    });
                }
                Frame::Raft(Packet {
                    from,
                    to,
                    msgs,
                    quiet,
                })
            }
            CONTROL => Frame::Control {
                from,
                to,
                msg: read_control(&mut r)?,
            },
            _ => return None,
        };
        r.done().then_some((f, stamp))
    }
}

fn len(n: usize) -> u32 {
    u32::try_from(n).expect("fewer than 4 G")
}

fn bool(r: &mut Reader<'_>) -> Option<bool> {
    match r.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn message(w: &mut Writer, m: &Message) {
    w.u64(m.from);
    w.u64(m.to);
    w.u64(m.term);
    match &m.body {
        Body::PreVote {
            last_index,
            last_term,
        } => {
            w.u8(1);
            w.u64(*last_index);
            w.u64(*last_term);
        }
        Body::PreVoteResp { granted } => {
            w.u8(2);
            w.u8(u8::from(*granted));
        }
        Body::Vote {
            last_index,
            last_term,
        } => {
            w.u8(3);
            w.u64(*last_index);
            w.u64(*last_term);
        }
        Body::VoteResp { granted } => {
            w.u8(4);
            w.u8(u8::from(*granted));
        }
        Body::Append {
            prev_index,
            prev_term,
            entries,
            commit,
        } => {
            w.u8(5);
            w.u64(*prev_index);
            w.u64(*prev_term);
            w.u32(len(entries.len()));
            for e in entries {
                w.entry(e);
            }
            w.u64(*commit);
        }
        Body::AppendResp {
            index,
            refused,
            hint,
        } => {
            w.u8(6);
            w.u64(*index);
            w.u8(u8::from(*refused));
            w.u64(*hint);
        }
        Body::Heartbeat { commit, round } => {
            w.u8(7);
            w.u64(*commit);
            w.u64(*round);
        }
        Body::Snapshot { snapshot } => {
            w.u8(8);
            w.snapshot(snapshot);
        }
        Body::HeartbeatResp { last, round } => {
            w.u8(9);
            w.u64(*last);
            w.u64(*round);
        }
        Body::TimeoutNow => w.u8(10),
        Body::TransferVote {
            last_index,
            last_term,
        } => {
            w.u8(11);
            w.u64(*last_index);
            w.u64(*last_term);
        }
    }
}

fn read_message(r: &mut Reader<'_>) -> Option<Message> {
    let from = r.u64()?;
    let to = r.u64()?;
    let term = r.u64()?;
    let body = match r.u8()? {
        1 => Body::PreVote {
            last_index: r.u64()?,
            last_term: r.u64()?,
        },
        2 => Body::PreVoteResp { granted: bool(r)? },
        3 => Body::Vote {
            last_index: r.u64()?,
            last_term: r.u64()?,
        },
        4 => Body::VoteResp { granted: bool(r)? },
        5 => {
            let prev_index = r.u64()?;
            let prev_term = r.u64()?;
            let mut entries = Vec::new();
            for _ in 0..r.u32()? {
                entries.push(r.entry()?);
            }
            Body::Append {
                prev_index,
                prev_term,
                entries,
                commit: r.u64()?,
            }
        }
        6 => Body::AppendResp {
            index: r.u64()?,
            refused: bool(r)?,
            hint: r.u64()?,
        },
        7 => Body::Heartbeat {
            commit: r.u64()?,
            round: r.u64()?,
        },
        8 => Body::Snapshot {
            snapshot: r.snapshot()?,
        },
        9 => Body::HeartbeatResp {
            last: r.u64()?,
            round: r.u64()?,
        },
        10 => Body::TimeoutNow,
        11 => Body::TransferVote {
            last_index: r.u64()?,
            last_term: r.u64()?,
        },
        _ => return None,
    };
    Some(Message {
        from,
        to,
        term,
        body,
    })
}

fn report(w: &mut Writer, r: &Report) {
    w.u64(r.range);
    w.u64(r.term);
    w.bytes(&r.desc.encode());
    w.u8(u8::from(r.frozen));
    w.ids(&r.voters);
    w.ids(&r.learners);
    w.u8(u8::from(r.changing));
    w.ids(&r.caught_up);
    w.u64(r.members_at);
    w.u64(r.bytes);
    w.u64(r.rate);
    match &r.split_at {
        Some(at) => {
            w.u8(1 + u8::from(r.by_load));
            w.bytes(at);
        }
        None => w.u8(0),
    }
}

fn read_report(r: &mut Reader<'_>) -> Option<Report> {
    Some(Report {
        range: r.u64()?,
        term: r.u64()?,
        desc: Descriptor::decode(r.bytes()?).ok()?,
        frozen: bool(r)?,
        voters: r.ids()?,
        learners: r.ids()?,
        changing: bool(r)?,
        caught_up: r.ids()?,
        members_at: r.u64()?,
        bytes: r.u64()?,
        rate: r.u64()?,
        split_at: None,
        by_load: false,
    })
    .and_then(|mut rep| {
        match r.u8()? {
            0 => {}
            k @ (1 | 2) => {
                rep.split_at = Some(r.bytes()?.to_vec());
                rep.by_load = k == 2;
            }
            _ => return None,
        }
        Some(rep)
    })
}

fn control(w: &mut Writer, m: &Control) {
    match m {
        Control::Heartbeat(hb) => {
            w.u8(1);
            w.u64(hb.node);
            w.u64(hb.cluster);
            w.bytes(&hb.address);
            w.bytes(&hb.locality);
            w.u64(hb.history_len);
            w.u32(len(hb.led.len()));
            for r in &hb.led {
                report(w, r);
            }
            w.u32(len(hb.frozen.len()));
            for &(g, generation) in &hb.frozen {
                w.u64(g);
                w.u64(generation);
            }
            w.u64(hb.directory);
            w.u32(len(hb.silent.len()));
            for &(n, ticks) in &hb.silent {
                w.u64(n);
                w.u64(ticks);
            }
            w.u32(len(hb.orphans.len()));
            for &(g, at) in &hb.orphans {
                w.u64(g);
                w.u64(at);
            }
            w.u8(u8::from(hb.slow));
            hb.build.write(w);
        }
        Control::Ack(a) => {
            w.u8(2);
            w.u64(a.cluster);
            a.source.encode(w);
            w.u64(a.history_from);
            w.u32(len(a.history.len()));
            for c in &a.history {
                w.bytes(&encode_change(c));
            }
            w.u8(u8::from(a.refused));
            w.u8(u8::from(a.gone));
            match &a.directory {
                None => w.u8(0),
                Some(d) => {
                    w.u8(1);
                    w.u64(d.version);
                    w.u32(len(d.nodes.len()));
                    for (n, r) in &d.nodes {
                        w.u64(*n);
                        w.bytes(&r.encode());
                    }
                    w.u32(len(d.ranges.len()));
                    for r in &d.ranges {
                        w.bytes(&r.desc.encode());
                        w.ids(&r.voters);
                        // Nodes are numbered from 1: 0 is none.
                        w.u64(r.leader.unwrap_or(0));
                    }
                }
            }
            w.u32(len(a.collect.len()));
            for &(g, at) in &a.collect {
                w.u64(g);
                w.u64(at);
            }
            w.u32(a.level);
            w.u32(a.fence);
        }
        Control::Admin { range, command } => {
            w.u8(3);
            w.u64(*range);
            w.bytes(command);
        }
        Control::Membership {
            range,
            from,
            voters,
            learners,
        } => {
            w.u8(4);
            w.u64(*range);
            w.ids(&from.0);
            w.ids(&from.1);
            w.ids(voters);
            w.ids(learners);
        }
        Control::Time { id, count } => {
            w.u8(6);
            w.u64(*id);
            w.u32(*count);
        }
        Control::Timestamps { id, first, count } => {
            w.u8(7);
            w.u64(*id);
            w.u64(first.raw());
            w.u32(*count);
        }
        Control::Lead { range, to } => {
            w.u8(8);
            w.u64(*range);
            w.u64(*to);
        }
        Control::NotDriver { hint } => {
            w.u8(5);
            // Nodes are numbered from 1: 0 is none.
            w.u64(hint.as_ref().map_or(0, |h| h.0));
            w.bytes(hint.as_ref().map_or(&[][..], |h| &h.1[..]));
        }
    }
}

fn read_control(r: &mut Reader<'_>) -> Option<Control> {
    Some(match r.u8()? {
        1 => {
            let node = r.u64()?;
            let cluster = r.u64()?;
            let address = r.bytes()?.to_vec();
            let locality = r.bytes()?.to_vec();
            let history_len = r.u64()?;
            let mut led = Vec::new();
            for _ in 0..r.u32()? {
                led.push(read_report(r)?);
            }
            let mut frozen = Vec::new();
            for _ in 0..r.u32()? {
                frozen.push((r.u64()?, r.u64()?));
            }
            Control::Heartbeat(Heartbeat {
                node,
                cluster,
                address,
                locality,
                history_len,
                led,
                frozen,
                directory: r.u64()?,
                silent: {
                    let mut silent = Vec::new();
                    for _ in 0..r.u32()? {
                        silent.push((r.u64()?, r.u64()?));
                    }
                    silent
                },
                orphans: {
                    let mut orphans = Vec::new();
                    for _ in 0..r.u32()? {
                        orphans.push((r.u64()?, r.u64()?));
                    }
                    orphans
                },
                slow: bool(r)?,
                build: NodeBuild::read(r)?,
            })
        }
        2 => {
            let cluster = r.u64()?;
            let source = Source::decode(r)?;
            let history_from = r.u64()?;
            let mut history = Vec::new();
            for _ in 0..r.u32()? {
                history.push(decode_change(r.bytes()?)?);
            }
            let refused = bool(r)?;
            let gone = bool(r)?;
            let directory = match r.u8()? {
                0 => None,
                1 => {
                    let version = r.u64()?;
                    let mut nodes = Vec::new();
                    for _ in 0..r.u32()? {
                        nodes.push((r.u64()?, NodeRecord::decode(r.bytes()?)?));
                    }
                    let mut ranges = Vec::new();
                    for _ in 0..r.u32()? {
                        let desc = Descriptor::decode(r.bytes()?).ok()?;
                        let voters = r.ids()?;
                        let leader = r.u64()?;
                        ranges.push(DirRange {
                            desc,
                            voters,
                            leader: (leader != 0).then_some(leader),
                        });
                    }
                    Some(Directory {
                        version,
                        nodes,
                        ranges,
                    })
                }
                _ => return None,
            };
            Control::Ack(Ack {
                cluster,
                source,
                history_from,
                history,
                refused,
                gone,
                directory,
                collect: {
                    let mut collect = Vec::new();
                    for _ in 0..r.u32()? {
                        collect.push((r.u64()?, r.u64()?));
                    }
                    collect
                },
                level: r.u32()?,
                fence: r.u32()?,
            })
        }
        3 => Control::Admin {
            range: r.u64()?,
            command: r.bytes()?.to_vec(),
        },
        4 => Control::Membership {
            range: r.u64()?,
            from: (r.ids()?, r.ids()?),
            voters: r.ids()?,
            learners: r.ids()?,
        },
        6 => Control::Time {
            id: r.u64()?,
            count: r.u32()?,
        },
        7 => Control::Timestamps {
            id: r.u64()?,
            first: Hybrid::from_raw(r.u64()?),
            count: r.u32()?,
        },
        8 => Control::Lead {
            range: r.u64()?,
            to: r.u64()?,
        },
        5 => {
            let hint = r.u64()?;
            let address = r.bytes()?.to_vec();
            Control::NotDriver {
                hint: (hint != 0).then_some((hint, address)),
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::range::Change;
    use crate::{Entry, Kind, Membership, Snapshot};

    fn desc() -> Descriptor {
        Descriptor {
            id: 4,
            start: vec![1, 2],
            end: Some(vec![3]),
            generation: 7,
            sticky: true,
            forced: false,
        }
    }

    fn round_trip(f: Frame) {
        let at = f.encode_at(0xfeed);
        assert_eq!(Frame::decode_at(&at), Some((f.clone(), 0xfeed)), "{f:?}");
        let b = f.encode();
        assert_eq!(Frame::decode(&b), Some(f.clone()), "{f:?}");
        // Cut anywhere, or one byte too many: refused.
        for cut in 0..b.len() {
            assert_eq!(Frame::decode(&b[..cut]), None, "cut at {cut}");
        }
        let mut long = b.clone();
        long.push(0);
        assert_eq!(Frame::decode(&long), None);
    }

    #[test]
    fn packets_round_trip() {
        let m = |body| Message {
            from: 1,
            to: 2,
            term: 9,
            body,
        };
        let membership = Membership {
            voters: vec![1, 2],
            outgoing: vec![1, 3],
            learners: vec![4],
        };
        let bodies = vec![
            Body::PreVote {
                last_index: 5,
                last_term: 4,
            },
            Body::PreVoteResp { granted: true },
            Body::Vote {
                last_index: 5,
                last_term: 4,
            },
            Body::VoteResp { granted: false },
            Body::Append {
                prev_index: 3,
                prev_term: 2,
                entries: vec![
                    Entry {
                        term: 9,
                        index: 4,
                        kind: Kind::Noop,
                    },
                    Entry {
                        term: 9,
                        index: 5,
                        kind: Kind::Command(b"put".to_vec()),
                    },
                    Entry {
                        term: 9,
                        index: 6,
                        kind: Kind::Membership(membership.clone()),
                    },
                ],
                commit: 4,
            },
            Body::AppendResp {
                index: 6,
                refused: true,
                hint: 2,
            },
            Body::Heartbeat {
                commit: 6,
                round: 11,
            },
            Body::Snapshot {
                snapshot: Snapshot {
                    index: 6,
                    term: 9,
                    membership,
                    data: Arc::new(vec![7; 100]),
                },
            },
            Body::HeartbeatResp { last: 6, round: 11 },
            Body::TimeoutNow,
            Body::TransferVote {
                last_index: 6,
                last_term: 9,
            },
        ];
        round_trip(Frame::Raft(Packet {
            from: 1,
            to: 2,
            msgs: bodies
                .into_iter()
                .enumerate()
                .map(|(g, b)| (g as u64 + 1, m(b)))
                .collect(),
            quiet: vec![Quiesce {
                group: 3,
                term: 9,
                commit: 6,
            }],
        }));
        round_trip(Frame::Raft(Packet {
            from: u64::MAX,
            to: 1,
            msgs: Vec::new(),
            quiet: Vec::new(),
        }));
    }

    #[test]
    fn control_messages_round_trip() {
        let report = Report {
            range: 4,
            term: 3,
            desc: desc(),
            frozen: true,
            voters: vec![1, 2, 3],
            learners: vec![5],
            changing: true,
            caught_up: vec![5],
            members_at: 31,
            bytes: 1 << 30,
            rate: 2600,
            split_at: Some(vec![7, 7]),
            by_load: true,
        };
        for msg in [
            Control::Heartbeat(Heartbeat {
                node: 0xdead_beef,
                cluster: 77,
                address: b"127.0.0.1:20035".to_vec(),
                locality: b"region=eu,zone=a".to_vec(),
                history_len: 3,
                led: vec![report.clone(), report],
                frozen: vec![(4, 7)],
                directory: 9,
                silent: vec![(2, 0), (3, 500)],
                orphans: vec![(5, 0), (6, 40)],
                slow: true,
                build: NodeBuild {
                    release: 1 << 21,
                    reads: 2,
                    knows: 1,
                    hold: false,
                },
            }),
            Control::Ack(Ack {
                cluster: 77,
                source: Source::Oracle,
                history_from: 1,
                history: vec![
                    Change::Split {
                        left: 2,
                        right: 4,
                        generation: 1,
                    },
                    Change::Merge {
                        left: 2,
                        right: 4,
                        span: desc(),
                        generation: 8,
                    },
                ],
                refused: false,
                gone: false,
                directory: None,
                collect: Vec::new(),
                level: 1,
                fence: 2,
            }),
            Control::Ack(Ack {
                cluster: 77,
                source: Source::Hlc {
                    max_offset: 250_000,
                },
                history_from: 0,
                history: Vec::new(),
                refused: true,
                gone: true,
                directory: Some(Directory {
                    version: 3 << 32 | 5,
                    nodes: vec![(
                        2,
                        NodeRecord {
                            address: b"10.0.0.2:20035".to_vec(),
                            locality: b"zone=b".to_vec(),
                            state: crate::driver::NodeState::Decommissioning,
                            build: NodeBuild::default(),
                        },
                    )],
                    ranges: vec![
                        DirRange {
                            desc: desc(),
                            voters: vec![1, 2, 3],
                            leader: Some(2),
                        },
                        DirRange {
                            desc: desc(),
                            voters: Vec::new(),
                            leader: None,
                        },
                    ],
                }),
                collect: vec![(7, 12)],
                level: 3,
                fence: 3,
            }),
            Control::Admin {
                range: 4,
                command: vec![1, 2, 3],
            },
            Control::Membership {
                range: 4,
                from: (vec![1, 2, 3], vec![]),
                voters: vec![1, 2, 3],
                learners: vec![5],
            },
            Control::NotDriver {
                hint: Some((2, b"10.0.0.2:20035".to_vec())),
            },
            Control::NotDriver {
                hint: Some((2, Vec::new())),
            },
            Control::NotDriver { hint: None },
            Control::Lead { range: 4, to: 3 },
            Control::Time { id: 9, count: 3 },
            Control::Timestamps {
                id: 9,
                first: Hybrid::new(1_765_000_000_000_000, 7),
                count: 3,
            },
        ] {
            round_trip(Frame::Control {
                from: 3,
                to: 9,
                msg,
            });
        }
    }
}
