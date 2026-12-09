// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Fixed-width little-endian encoding of what a member persists.

use std::sync::Arc;

use crate::{Entry, HardState, Kind, Membership, NodeId, Snapshot};

#[derive(Default)]
pub(crate) struct Writer(pub(crate) Vec<u8>);

impl Writer {
    pub(crate) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub(crate) fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.u32(u32::try_from(b.len()).expect("under 4 GiB"));
        self.0.extend_from_slice(b);
    }
    pub(crate) fn entry(&mut self, e: &Entry) {
        self.u64(e.index);
        self.u64(e.term);
        match &e.kind {
            Kind::Noop => self.u8(0),
            Kind::Command(c) => {
                self.u8(1);
                self.bytes(c);
            }
            Kind::Membership(m) => {
                self.u8(2);
                self.membership(m);
            }
        }
    }
    pub(crate) fn ids(&mut self, ids: &[NodeId]) {
        self.u32(u32::try_from(ids.len()).expect("fewer"));
        for &i in ids {
            self.u64(i);
        }
    }
    pub(crate) fn membership(&mut self, m: &Membership) {
        self.ids(&m.voters);
        self.ids(&m.outgoing);
        self.ids(&m.learners);
    }
    pub(crate) fn hard_state(&mut self, h: &HardState) {
        self.u64(h.term);
        // Members are numbered from 1: 0 is no vote.
        self.u64(h.vote.unwrap_or(0));
        self.u64(h.commit);
    }
    pub(crate) fn snapshot(&mut self, s: &Snapshot) {
        self.u64(s.index);
        self.u64(s.term);
        self.membership(&s.membership);
        self.bytes(&s.data);
    }
}

pub(crate) struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }
    pub(crate) fn done(&self) -> bool {
        self.at == self.b.len()
    }
    /// What is left, all taken.
    pub(crate) fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.at..];
        self.at = self.b.len();
        s
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    pub(crate) fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|s| u32::from_le_bytes(s.try_into().expect("4")))
    }
    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|s| u64::from_le_bytes(s.try_into().expect("8")))
    }
    pub(crate) fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub(crate) fn entry(&mut self) -> Option<Entry> {
        let index = self.u64()?;
        let term = self.u64()?;
        let kind = match self.u8()? {
            0 => Kind::Noop,
            1 => Kind::Command(self.bytes()?.to_vec()),
            2 => Kind::Membership(self.membership()?),
            _ => return None,
        };
        Some(Entry { term, index, kind })
    }
    pub(crate) fn ids(&mut self) -> Option<Vec<NodeId>> {
        let n = self.u32()?;
        (0..n).map(|_| self.u64()).collect()
    }
    pub(crate) fn membership(&mut self) -> Option<Membership> {
        Some(Membership {
            voters: self.ids()?,
            outgoing: self.ids()?,
            learners: self.ids()?,
        })
    }
    pub(crate) fn hard_state(&mut self) -> Option<HardState> {
        let term = self.u64()?;
        let vote = self.u64()?;
        let commit = self.u64()?;
        Some(HardState {
            term,
            vote: (vote != 0).then_some(vote),
            commit,
        })
    }
    pub(crate) fn snapshot(&mut self) -> Option<Snapshot> {
        let index = self.u64()?;
        let term = self.u64()?;
        let membership = self.membership()?;
        let data = Arc::new(self.bytes()?.to_vec());
        Some(Snapshot {
            index,
            term,
            membership,
            data,
        })
    }
}
