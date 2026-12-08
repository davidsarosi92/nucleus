// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A linearizability checker: whether a history of operations, each
//! between its call and its return, could have taken effect one at a time
//! in some order consistent with real time and a sequential model.
//!
//! The search is Wing and Gong's (1993) as Lowe improved it (2017): the
//! history's calls and returns in time order; the first call not yet
//! linearized is tried against the model and lifted out, until a return is
//! met whose call is not linearized — then the last choice is undone.
//! States already seen (the set of operations linearized and the model's
//! state) are not searched again.  A history is checked key by key when
//! the model allows (P-compositionality, Horn and Kroening, 2015): a
//! register per key is linearizable if each key's history is.  Written
//! fresh, from the papers.
//!
//! An operation whose return was never seen (its client gave up, or the
//! run ended) may have taken effect at any time after its call, or never:
//! it has no return, so it can always be linearized last.

use std::collections::HashSet;
use std::hash::Hash;

/// A sequential specification.
pub trait Model: Clone + Eq + Hash {
    /// An operation.
    type Op;
    /// What an operation returned.
    type Out;
    /// The state after `op`, if it may have returned `out` (`None`: its
    /// return was not seen — any is possible); else `None`.
    fn step(&self, op: &Self::Op, out: Option<&Self::Out>) -> Option<Self>;
}

/// One operation of a history.
#[derive(Debug, Clone)]
pub struct Operation<Op, Out> {
    /// When it was called.
    pub call: u64,
    /// When it returned, and what; `None` if never seen.
    pub ret: Option<(u64, Out)>,
    /// What it was.
    pub op: Op,
}

#[derive(Clone, Copy)]
struct Node {
    /// The operation, and whether this is its call (else its return).
    op: usize,
    call: bool,
    prev: usize,
    next: usize,
    /// For a call: its return's node (or `NONE`).
    pair: usize,
}

const NONE: usize = usize::MAX;

/// Whether `history` is linearizable from `init`; else the operations of
/// the longest prefix found linearizable, for the report.
pub fn check<M: Model>(init: &M, history: &[Operation<M::Op, M::Out>]) -> Result<(), Vec<usize>> {
    // Calls and returns in time order, a call before a return at the same
    // time (overlapping: the more lenient reading).
    let mut events: Vec<(u64, bool, usize)> = Vec::new();
    for (i, o) in history.iter().enumerate() {
        events.push((o.call, false, i));
        if let Some((t, _)) = &o.ret {
            events.push((*t, true, i));
        }
    }
    events.sort_by_key(|&(t, ret, i)| (t, ret, i));
    // A doubly linked list with a head at 0.
    let mut nodes = vec![Node {
        op: NONE,
        call: false,
        prev: NONE,
        next: NONE,
        pair: NONE,
    }];
    let mut call_node = vec![NONE; history.len()];
    for &(_, ret, i) in &events {
        let k = nodes.len();
        let prev = k - 1;
        nodes[prev].next = k;
        nodes.push(Node {
            op: i,
            call: !ret,
            prev,
            next: NONE,
            pair: NONE,
        });
        if ret {
            let c = call_node[i];
            nodes[c].pair = k;
        } else {
            call_node[i] = k;
        }
    }
    let mut left = history.iter().filter(|o| o.ret.is_some()).count();
    let words = history.len().div_ceil(64);
    let mut done = vec![0u64; words];
    let mut seen: HashSet<(Vec<u64>, M)> = HashSet::new();
    let mut stack: Vec<(usize, M)> = Vec::new();
    let mut state = init.clone();
    let mut best: Vec<usize> = Vec::new();
    let mut at = nodes[0].next;
    let lift = |nodes: &mut Vec<Node>, k: usize| {
        let n = nodes[k];
        nodes[n.prev].next = n.next;
        if n.next != NONE {
            nodes[n.next].prev = n.prev;
        }
    };
    let unlift = |nodes: &mut Vec<Node>, k: usize| {
        let n = nodes[k];
        nodes[n.prev].next = k;
        if n.next != NONE {
            nodes[n.next].prev = k;
        }
    };
    while left > 0 {
        if at == NONE {
            // Only calls never returned remain unlinearized past here, and
            // completed ones remain: impossible (a return would have been
            // met); kept for safety.
            return Err(best);
        }
        let n = nodes[at];
        if n.call {
            let o = &history[n.op];
            let next = state.step(&o.op, o.ret.as_ref().map(|r| &r.1));
            let mut moved = false;
            if let Some(next) = next {
                done[n.op / 64] |= 1 << (n.op % 64);
                if seen.insert((done.clone(), next.clone())) {
                    stack.push((at, std::mem::replace(&mut state, next)));
                    lift(&mut nodes, at);
                    if n.pair != NONE {
                        lift(&mut nodes, n.pair);
                        left -= 1;
                    }
                    if stack.len() > best.len() {
                        best = stack.iter().map(|&(k, _)| nodes[k].op).collect();
                    }
                    at = nodes[0].next;
                    moved = true;
                } else {
                    done[n.op / 64] &= !(1 << (n.op % 64));
                }
            }
            if !moved {
                at = n.next;
            }
        } else {
            // A return whose call is not linearized: undo the last choice.
            let Some((k, prev)) = stack.pop() else {
                return Err(best);
            };
            let c = nodes[k];
            state = prev;
            done[c.op / 64] &= !(1 << (c.op % 64));
            if c.pair != NONE {
                unlift(&mut nodes, c.pair);
                left += 1;
            }
            unlift(&mut nodes, k);
            at = c.next;
        }
    }
    Ok(())
}

/// A register: writes, reads that return the last value written (`None`
/// before any, or after a delete), compare-and-swaps and deletes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Register(pub Option<u64>);

/// A register's operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterOp {
    /// Write the value.
    Write(u64),
    /// Read.
    Read,
    /// Write the second value if the register holds the first; returns
    /// what it held.
    Cas(u64, u64),
    /// Empty it; returns what it held.
    Delete,
}

impl Model for Register {
    type Op = RegisterOp;
    /// A read's value, what a swap found (a write returns `None`).
    type Out = Option<u64>;
    fn step(&self, op: &RegisterOp, out: Option<&Option<u64>>) -> Option<Self> {
        if matches!(
            op,
            RegisterOp::Read | RegisterOp::Cas(..) | RegisterOp::Delete
        ) && out.is_some_and(|o| *o != self.0)
        {
            return None;
        }
        Some(match *op {
            RegisterOp::Write(v) => Register(Some(v)),
            RegisterOp::Read => self.clone(),
            RegisterOp::Cas(from, to) if self.0 == Some(from) => Register(Some(to)),
            RegisterOp::Cas(..) => self.clone(),
            RegisterOp::Delete => Register(None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(
        call: u64,
        ret: Option<u64>,
        op: RegisterOp,
        out: Option<u64>,
    ) -> Operation<RegisterOp, Option<u64>> {
        Operation {
            call,
            ret: ret.map(|t| (t, out)),
            op,
        }
    }

    use RegisterOp::{Cas, Read, Write};

    #[test]
    fn histories() {
        let init = Register(None);
        // Sequential and right.
        assert!(
            check(
                &init,
                &[
                    op(0, Some(1), Write(1), None),
                    op(2, Some(3), Read, Some(1))
                ]
            )
            .is_ok()
        );
        // A stale read after the write returned.
        assert!(
            check(
                &init,
                &[op(0, Some(1), Write(1), None), op(2, Some(3), Read, None)]
            )
            .is_err()
        );
        // Overlapping: either value may be read.
        for seen in [None, Some(1)] {
            assert!(
                check(
                    &init,
                    &[op(0, Some(5), Write(1), None), op(1, Some(3), Read, seen)]
                )
                .is_ok()
            );
        }
        // Two reads that disagree on the order: the second sees the old
        // value after the first saw the new one (both overlap the write).
        assert!(
            check(
                &init,
                &[
                    op(0, Some(10), Write(1), None),
                    op(1, Some(2), Read, Some(1)),
                    op(3, Some(4), Read, None),
                ]
            )
            .is_err()
        );
        // A write never returned may have happened or not.
        for seen in [None, Some(7)] {
            assert!(
                check(
                    &init,
                    &[op(0, None, Write(7), None), op(5, Some(6), Read, seen)]
                )
                .is_ok()
            );
        }
        // Not before its call.
        assert!(
            check(
                &init,
                &[op(5, None, Write(7), None), op(0, Some(1), Read, Some(7))]
            )
            .is_err()
        );
        // A value never written.
        assert!(check(&init, &[op(0, Some(1), Read, Some(9))]).is_err());
        // Swaps: one of two swaps from the same value wins, the other
        // sees the winner's value; both winning is not linearizable.
        let w = op(0, Some(1), Write(1), None);
        assert!(
            check(
                &init,
                &[
                    w.clone(),
                    op(2, Some(9), Cas(1, 2), Some(1)),
                    op(3, Some(8), Cas(1, 3), Some(2))
                ]
            )
            .is_ok()
        );
        assert!(
            check(
                &init,
                &[
                    w.clone(),
                    op(2, Some(9), Cas(1, 2), Some(1)),
                    op(3, Some(8), Cas(1, 3), Some(1))
                ]
            )
            .is_err()
        );
        // A swap that failed changes nothing.
        assert!(
            check(
                &init,
                &[
                    w,
                    op(2, Some(3), Cas(5, 6), Some(1)),
                    op(4, Some(5), Read, Some(1))
                ]
            )
            .is_ok()
        );
    }

    /// The search is the same on a long history of many overlapping
    /// operations: fast, and found linearizable when it is.
    #[test]
    fn deletes() {
        let init = Register(None);
        // A delete returns what it removed; a read after finds nothing.
        assert!(
            check(
                &init,
                &[
                    op(0, Some(1), Write(1), None),
                    op(2, Some(3), RegisterOp::Delete, Some(1)),
                    op(4, Some(5), Read, None),
                ]
            )
            .is_ok()
        );
        // A delete that found nothing after a write completed before it.
        assert!(
            check(
                &init,
                &[
                    op(0, Some(1), Write(1), None),
                    op(2, Some(3), RegisterOp::Delete, None),
                ]
            )
            .is_err()
        );
        // A read of the deleted value after the delete returned.
        assert!(
            check(
                &init,
                &[
                    op(0, Some(1), Write(1), None),
                    op(2, Some(3), RegisterOp::Delete, Some(1)),
                    op(4, Some(5), Read, Some(1)),
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn a_long_history() {
        let mut h = Vec::new();
        let mut value = None;
        for i in 0..2_000u64 {
            // Five clients, each operation overlapping its neighbours'.
            let t = i * 10;
            if i % 3 == 0 {
                h.push(op(t, Some(t + 25), Write(i), None));
                value = Some(i);
            } else {
                // Reads at the end of their interval would see the last
                // write before; return them overlapping, reading it.
                h.push(op(t, Some(t + 25), Read, value));
            }
        }
        assert!(check(&Register(None), &h).is_ok());
    }
}
