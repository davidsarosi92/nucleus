// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A group's log: entries from its snapshot's point on, and which of them
//! are persisted, committed and applied.

use crate::{Entry, Index, Term};

/// The log as a member holds it.  Indexes start at 1; the snapshot's
/// point (index 0, term 0 until §M19 R2 compacts) stands for every entry
/// before the first held.
#[derive(Debug, Clone, Default)]
pub struct Log {
    /// The last index and term the entries held follow.
    snap: (Index, Term),
    entries: Vec<Entry>,
    /// Entries from here on are not yet handed out to persist (a
    /// truncation moves it back).
    unstable: Index,
    /// The last index persisted.
    stable: Index,
    /// The last index known committed.
    pub(crate) commit: Index,
    /// The last index handed out to apply.
    pub(crate) applied: Index,
}

impl Log {
    /// A log holding `entries` after the snapshot's point, all persisted,
    /// `commit` of them committed, `applied` applied.
    pub fn restore(
        snap: (Index, Term),
        entries: Vec<Entry>,
        commit: Index,
        applied: Index,
    ) -> Self {
        let last = snap.0 + entries.len() as Index;
        debug_assert!(
            entries
                .iter()
                .enumerate()
                .all(|(i, e)| e.index == snap.0 + 1 + i as Index)
        );
        Self {
            snap,
            entries,
            unstable: last + 1,
            stable: last,
            commit: commit.min(last).max(snap.0),
            applied: applied.min(last).max(snap.0),
        }
    }

    /// The last index.
    pub fn last_index(&self) -> Index {
        self.snap.0 + self.entries.len() as Index
    }

    /// The last entry's term.
    pub fn last_term(&self) -> Term {
        self.entries.last().map_or(self.snap.1, |e| e.term)
    }

    /// The term of the entry at `i`, if the log knows it.
    pub fn term(&self, i: Index) -> Option<Term> {
        if i == self.snap.0 {
            Some(self.snap.1)
        } else if i < self.snap.0 || i > self.last_index() {
            None
        } else {
            Some(self.entries[(i - self.snap.0 - 1) as usize].term)
        }
    }

    /// The entry at `i`, if held.
    pub fn entry(&self, i: Index) -> Option<&Entry> {
        if i <= self.snap.0 {
            None
        } else {
            self.entries.get((i - self.snap.0 - 1) as usize)
        }
    }

    /// The entries `from..=to` (as many as held).
    pub fn slice(&self, from: Index, to: Index) -> &[Entry] {
        let lo = from.max(self.snap.0 + 1);
        let hi = to.min(self.last_index());
        if lo > hi {
            return &[];
        }
        &self.entries[(lo - self.snap.0 - 1) as usize..(hi - self.snap.0) as usize]
    }

    /// The snapshot's point.
    pub fn snapshot_point(&self) -> (Index, Term) {
        self.snap
    }

    /// The last index persisted.
    pub fn stable_index(&self) -> Index {
        self.stable
    }

    /// The last index known committed.
    pub fn commit_index(&self) -> Index {
        self.commit
    }

    /// The last index handed out to apply.
    pub fn applied_index(&self) -> Index {
        self.applied
    }

    /// Whether a log ending at `index` and `term` is at least as up to date
    /// as this one (Raft §5.4.1).
    pub fn is_up_to_date(&self, index: Index, term: Term) -> bool {
        term > self.last_term() || (term == self.last_term() && index >= self.last_index())
    }

    /// Appends `e` at the end.
    pub(crate) fn push(&mut self, e: Entry) {
        debug_assert_eq!(e.index, self.last_index() + 1);
        self.entries.push(e);
    }

    /// The leader's entries after `prev`: those already held with the
    /// same term are kept (a message repeated or late changes nothing),
    /// the first that differs and everything after it replaced.  Never
    /// truncates committed entries.
    pub(crate) fn merge(&mut self, entries: &[Entry]) {
        for e in entries {
            match self.term(e.index) {
                Some(t) if t == e.term => continue,
                Some(_) => {
                    assert!(
                        e.index > self.commit,
                        "a committed entry ({}) would be replaced",
                        e.index
                    );
                    self.entries.truncate((e.index - self.snap.0 - 1) as usize);
                    self.unstable = self.unstable.min(e.index);
                    self.stable = self.stable.min(e.index - 1);
                    self.entries.push(e.clone());
                }
                None if e.index == self.last_index() + 1 => self.entries.push(e.clone()),
                // Before the snapshot: held already, committed.
                None if e.index <= self.snap.0 => continue,
                None => unreachable!("entries past a gap"),
            }
        }
    }

    /// The entries to persist now (from the first not yet handed out).
    pub(crate) fn take_unstable(&mut self) -> Vec<Entry> {
        let from = self.unstable;
        self.unstable = self.last_index() + 1;
        self.slice(from, self.last_index()).to_vec()
    }

    /// Entries up to `i` persisted (if `i` still holds `term`).
    pub(crate) fn stable_to(&mut self, i: Index, term: Term) {
        if self.term(i) == Some(term) && i > self.stable && i < self.unstable {
            self.stable = i;
        }
    }

    /// The committed entries not yet handed out to apply.
    pub(crate) fn take_committed(&mut self) -> Vec<Entry> {
        let to = self.commit;
        let from = self.applied + 1;
        self.applied = self.applied.max(to);
        self.slice(from, to).to_vec()
    }

    /// The entries up to `index` dropped: a snapshot of the state machine
    /// there stands for them (`index` at most what was applied).
    pub(crate) fn compact(&mut self, index: Index) {
        if index <= self.snap.0 {
            return;
        }
        assert!(index <= self.applied, "compacted past what was applied");
        let term = self.term(index).expect("held");
        self.entries.drain(..(index - self.snap.0) as usize);
        self.snap = (index, term);
    }

    /// A snapshot at `point` installed: the log after it, if it holds the
    /// snapshot's last entry, kept; else emptied there.  Committed and
    /// applied up to it.
    pub(crate) fn install(&mut self, point: (Index, Term)) {
        let (index, term) = point;
        if self.term(index) == Some(term) && index >= self.snap.0 {
            self.entries.drain(..(index - self.snap.0) as usize);
            self.stable = self.stable.max(index);
            self.unstable = self.unstable.max(index + 1);
        } else {
            self.entries.clear();
            self.stable = index;
            self.unstable = index + 1;
        }
        self.snap = point;
        self.commit = self.commit.max(index);
        self.applied = self.applied.max(index);
    }

    /// Where a follower's log and the leader's may agree, given the leader
    /// asked at `index` with `term` and was refused: the last index at or
    /// before it whose term is at most `term` (etcd's `findConflictByTerm`:
    /// a whole term skipped a round trip, not one entry).
    pub(crate) fn hint(&self, index: Index, term: Term) -> Index {
        let mut i = index.min(self.last_index());
        while i > self.snap.0 {
            match self.term(i) {
                Some(t) if t <= term => break,
                _ => i -= 1,
            }
        }
        i
    }
}
