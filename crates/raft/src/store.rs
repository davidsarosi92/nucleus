// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A node's Raft storage: every group's hard state, snapshot and log in
//! one append-only file of records, written once a round for all groups
//! (TiKV's batch system: one write and one sync, however many groups had
//! something to persist).
//!
//! A record is `[length u32][crc32c u32][group u64][tag u8][body]`, the
//! checksum over everything after it.  Recovery reads the records in
//! order and stops at the first that is short, damaged or empty — a torn
//! write's zeros make an empty record whose checksum holds — truncating
//! the file there: only what was never synced, so never acknowledged,
//! follows.  When a segment outgrows its limit the live state of every
//! group is written to a new segment between a *begin* and an *end*
//! record, synced, and the older segments removed; a new segment without
//! its end (a crash while it was written) is discarded whole.
//!
//! A group removed for good (its range merged into another, PLAN.md §M19
//! R5b) leaves a *tombstone*: its state goes, and the id is refused
//! from then on — a late message must not bring the group back.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nucleus_platform::{File, FileSystem, OpenMode};

use crate::codec::{Reader, Writer};
use crate::{Entry, HardState, Index, Snapshot};

const HARD_STATE: u8 = 1;
const ENTRIES: u8 = 2;
const SNAPSHOT: u8 = 3;
const BEGIN: u8 = 4;
const END: u8 = 5;
const TOMBSTONE: u8 = 6;
const FORGET: u8 = 7;

/// A group's state as persisted.
#[derive(Debug, Clone, Default)]
pub struct GroupState {
    /// Its term, vote and commit.
    pub hard: HardState,
    /// The snapshot its log follows.
    pub snapshot: Option<Snapshot>,
    /// Its log after the snapshot.
    pub entries: Vec<Entry>,
}

impl GroupState {
    fn apply(&mut self, tag: u8, r: &mut Reader<'_>) -> Option<()> {
        match tag {
            HARD_STATE => self.hard = r.hard_state()?,
            ENTRIES => {
                let n = r.u32()?;
                let mut es = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    es.push(r.entry()?);
                }
                if let Some(first) = es.first() {
                    self.entries.retain(|e| e.index < first.index);
                    let after = self.snapshot.as_ref().map_or(0, |s| s.index);
                    let next = self.entries.last().map_or(after, |e| e.index) + 1;
                    if first.index != next {
                        return None;
                    }
                    self.entries.extend(es);
                }
            }
            SNAPSHOT => {
                let s = r.snapshot()?;
                let holds = self
                    .entries
                    .iter()
                    .any(|e| e.index == s.index && e.term == s.term);
                if holds {
                    self.entries.retain(|e| e.index > s.index);
                } else {
                    self.entries.clear();
                }
                self.snapshot = Some(s);
            }
            _ => return None,
        }
        Some(())
    }

    /// The index of its last entry.
    pub fn last_index(&self) -> Index {
        self.entries
            .last()
            .map(|e| e.index)
            .or(self.snapshot.as_ref().map(|s| s.index))
            .unwrap_or(0)
    }
}

/// A node's Raft storage.
pub struct LogStore {
    fs: Arc<dyn FileSystem>,
    dir: PathBuf,
    segment: u64,
    file: Box<dyn File>,
    size: u64,
    limit: u64,
    /// The size past which the segment is rewritten: the limit, or twice
    /// the live state last rewritten if more (else a live state past the
    /// limit is rewritten at every sync).
    rewrite_at: u64,
    /// Segments rewritten since opened.
    rewrites: u64,
    /// Records written since the last sync.
    pending: Vec<u8>,
    /// Every group's state as persisted (with what is pending): what a
    /// new segment starts from.
    groups: BTreeMap<u64, GroupState>,
    /// The groups removed for good.
    tombstones: std::collections::BTreeSet<u64>,
    /// Groups forgotten, each with its last term and vote: a member made
    /// again starts from them, so it never votes twice in a term.
    forgotten: BTreeMap<u64, HardState>,
}

impl std::fmt::Debug for LogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogStore")
            .field("dir", &self.dir)
            .field("segment", &self.segment)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

fn segment_path(dir: &Path, n: u64) -> PathBuf {
    dir.join(format!("raft-{n:016}.log"))
}

/// The segments in `dir`, in order.
fn segment_numbers(fs: &dyn FileSystem, dir: &Path) -> io::Result<Vec<u64>> {
    let mut v: Vec<u64> = fs
        .list_dir(dir)?
        .iter()
        .filter_map(|n| {
            n.to_str()?
                .strip_prefix("raft-")?
                .strip_suffix(".log")?
                .parse()
                .ok()
        })
        .collect();
    v.sort_unstable();
    Ok(v)
}

fn record(group: u64, tag: u8, body: &[u8], out: &mut Vec<u8>) {
    let mut payload = Vec::with_capacity(9 + body.len());
    payload.extend_from_slice(&group.to_le_bytes());
    payload.push(tag);
    payload.extend_from_slice(body);
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("under 4 GiB")
            .to_le_bytes(),
    );
    out.extend_from_slice(&nucleus_kernels::crc32c(&payload).to_le_bytes());
    out.extend_from_slice(&payload);
}

/// The records of `data` that are whole and sound: `(group, tag, body)`,
/// and where the sound ones end.
fn records(data: &[u8]) -> (Vec<(u64, u8, &[u8])>, usize) {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let len = u32::from_le_bytes(data[at..at + 4].try_into().expect("4")) as usize;
        let crc = u32::from_le_bytes(data[at + 4..at + 8].try_into().expect("4"));
        // A torn or foreign length can be near 4 GiB: on 32 bits the end
        // would overflow.
        let Some(payload) = (at + 8)
            .checked_add(len)
            .and_then(|end| data.get(at + 8..end))
        else {
            break;
        };
        if len < 9 || nucleus_kernels::crc32c(payload) != crc {
            break;
        }
        let group = u64::from_le_bytes(payload[..8].try_into().expect("8"));
        out.push((group, payload[8], &payload[9..]));
        at += 8 + len;
    }
    (out, at)
}

impl LogStore {
    /// The store in `dir` (made if absent), recovered; a segment is
    /// rewritten once past `limit` bytes.
    pub fn open(fs: Arc<dyn FileSystem>, dir: &Path, limit: u64) -> io::Result<Self> {
        // Each directory made durable in its parent: else a crash loses
        // it and every segment in it.
        let mut missing = Vec::new();
        let mut d = Some(dir);
        while let Some(p) = d {
            if fs.exists(p)? {
                break;
            }
            missing.push(p);
            d = p.parent();
        }
        if !missing.is_empty() {
            fs.create_dir_all(dir)?;
            for p in missing.iter().rev() {
                if let Some(parent) = p.parent() {
                    fs.sync_dir(parent)?;
                }
            }
        }
        let mut segments = Vec::new();
        for n in segment_numbers(fs.as_ref(), dir)? {
            let file = fs.open(&segment_path(dir, n), OpenMode::ReadWrite)?;
            let mut data = vec![0; file.size()? as usize];
            file.read_exact_at(&mut data, 0)?;
            segments.push((n, file, data));
        }
        let whole = |data: &[u8]| {
            let (recs, _) = records(data);
            recs.first().is_some_and(|r| r.1 == BEGIN) && recs.iter().any(|r| r.1 == END)
        };
        // The state starts at the newest segment rewritten whole; older
        // ones (a rewrite's leftovers) and a newer one begun but cut short
        // go.  None whole: nothing was ever made durable.
        let start = segments.iter().rposition(|(_, _, d)| whole(d));
        let mut gone = Vec::new();
        for (k, (n, _, data)) in segments.iter().enumerate() {
            let (recs, _) = records(data);
            let begun = recs.first().is_some_and(|r| r.1 == BEGIN);
            if start.is_none_or(|st| k < st || (k > st && begun)) {
                gone.push(*n);
            }
        }
        let mut groups: BTreeMap<u64, GroupState> = BTreeMap::new();
        let mut tombstones = std::collections::BTreeSet::new();
        let mut forgotten: BTreeMap<u64, HardState> = BTreeMap::new();
        let mut current: Option<(u64, u64)> = None;
        let kept: Vec<_> = segments
            .into_iter()
            .filter(|(n, _, _)| !gone.contains(n))
            .collect();
        let last = kept.last().map(|(n, _, _)| *n);
        for (n, file, data) in kept {
            let (recs, sound) = records(&data);
            if sound < data.len() && Some(n) != last {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("raft log segment {n} damaged at {sound}"),
                ));
            }
            for (group, tag, body) in recs {
                if tag == BEGIN || tag == END {
                    continue;
                }
                if tag == TOMBSTONE {
                    groups.remove(&group);
                    tombstones.insert(group);
                    continue;
                }
                if tag == FORGET {
                    let mut r = Reader::new(body);
                    let Some(h) = r.hard_state().filter(|_| r.done()) else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("raft log segment {n}: a bad record"),
                        ));
                    };
                    groups.remove(&group);
                    forgotten.insert(group, h);
                    continue;
                }
                let mut r = Reader::new(body);
                let g = groups.entry(group).or_default();
                if g.apply(tag, &mut r).is_none() || !r.done() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("raft log segment {n}: a bad record"),
                    ));
                }
            }
            if sound < data.len() {
                file.set_len(sound as u64)?;
                file.sync()?;
            }
            current = Some((n, sound as u64));
        }
        if !gone.is_empty() {
            for n in &gone {
                fs.remove_file(&segment_path(dir, *n))?;
            }
            fs.sync_dir(dir)?;
        }
        let (segment, size) = match current {
            Some(c) => c,
            None => {
                // A new store: a first segment begun and ended.
                let mut buf = Vec::new();
                record(0, BEGIN, &[], &mut buf);
                record(0, END, &[], &mut buf);
                let n = gone.iter().max().map_or(1, |n| n + 1);
                let f = fs.open(&segment_path(dir, n), OpenMode::Create)?;
                f.set_len(0)?;
                f.write_all_at(&buf, 0)?;
                f.sync()?;
                fs.sync_dir(dir)?;
                (n, buf.len() as u64)
            }
        };
        let file = fs.open(&segment_path(dir, segment), OpenMode::ReadWrite)?;
        Ok(Self {
            fs,
            dir: dir.to_path_buf(),
            segment,
            file,
            size,
            limit,
            rewrite_at: limit.max(2 * size),
            rewrites: 0,
            pending: Vec::new(),
            groups,
            tombstones,
            forgotten,
        })
        .map(|mut s: Self| {
            // A member made again, its own term not yet saved: the term and
            // vote it was forgotten with.
            for (g, f) in &s.forgotten {
                if let Some(st) = s.groups.get_mut(g)
                    && st.hard.term < f.term
                {
                    st.hard.term = f.term;
                    st.hard.vote = f.vote;
                }
            }
            s
        })
    }

    /// Every group's state as persisted (recovered, and what was saved
    /// since).
    pub fn groups(&self) -> &BTreeMap<u64, GroupState> {
        &self.groups
    }

    /// Group `group` removed for good: its state dropped, its id refused
    /// from now on (written at the next [`sync`](Self::sync)).
    pub fn tombstone(&mut self, group: u64) {
        self.groups.remove(&group);
        self.tombstones.insert(group);
        record(group, TOMBSTONE, &[], &mut self.pending);
    }

    /// Group `group`'s state dropped, its id not refused: the node may be
    /// made a member again (written at the next [`sync`](Self::sync)).
    pub fn forget(&mut self, group: u64, hard: HardState) {
        self.groups.remove(&group);
        let hard = HardState { commit: 0, ..hard };
        let mut w = Writer::default();
        w.hard_state(&hard);
        self.forgotten.insert(group, hard);
        record(group, FORGET, &w.0, &mut self.pending);
    }

    /// The term and vote group `group` was forgotten with, if it was: a
    /// member made again starts from them.
    pub fn forgotten(&self, group: u64) -> Option<HardState> {
        self.forgotten.get(&group).copied()
    }

    /// Whether group `group` was removed for good.
    pub fn is_tombstoned(&self, group: u64) -> bool {
        self.tombstones.contains(&group)
    }

    /// A group's ready to persist: its snapshot, entries and hard state,
    /// in that order, written at the next [`sync`](Self::sync).  A torn
    /// write keeps a prefix of the records: the hard state last, so its
    /// commit is never kept over a log that lost what it commits (etcd's
    /// WAL saves entries before state so too).  Kept without it, the
    /// entries are a log the node was sent and never acknowledged.
    pub fn save(
        &mut self,
        group: u64,
        snapshot: Option<&Snapshot>,
        hard: Option<HardState>,
        entries: &[Entry],
    ) {
        debug_assert!(!self.tombstones.contains(&group), "a group removed");
        let g = self.groups.entry(group).or_default();
        if let Some(s) = snapshot {
            let mut w = Writer::default();
            w.snapshot(s);
            g.apply(SNAPSHOT, &mut Reader::new(&w.0))
                .expect("own record");
            record(group, SNAPSHOT, &w.0, &mut self.pending);
        }
        if !entries.is_empty() {
            let mut w = Writer::default();
            w.u32(u32::try_from(entries.len()).expect("fewer"));
            for e in entries {
                w.entry(e);
            }
            g.apply(ENTRIES, &mut Reader::new(&w.0))
                .expect("entries follow the log");
            record(group, ENTRIES, &w.0, &mut self.pending);
        }
        if let Some(h) = hard {
            let mut w = Writer::default();
            w.hard_state(&h);
            g.hard = h;
            record(group, HARD_STATE, &w.0, &mut self.pending);
        }
    }

    /// What was saved written and synced: one write, one sync.  On an
    /// error nothing since the last sync may be taken as durable (a
    /// failed sync forgets its writes): the caller stops, as at a crash.
    pub fn sync(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.pending);
        self.file.write_all_at(&buf, self.size)?;
        self.file.sync()?;
        self.size += buf.len() as u64;
        if self.size > self.rewrite_at {
            self.rewrite()?;
        }
        Ok(())
    }

    /// Every group's live state into a new segment, the older removed.
    fn rewrite(&mut self) -> io::Result<()> {
        let mut buf = Vec::new();
        record(0, BEGIN, &[], &mut buf);
        // Groups forgotten — before those made again since, which replay
        // after them; one whose own term passed it needs it no longer.
        let groups = &self.groups;
        self.forgotten
            .retain(|g, h| groups.get(g).is_none_or(|s| s.hard.term <= h.term));
        for (&group, h) in &self.forgotten {
            let mut w = Writer::default();
            w.hard_state(h);
            record(group, FORGET, &w.0, &mut buf);
        }
        for (&group, g) in &self.groups {
            if let Some(s) = &g.snapshot {
                let mut w = Writer::default();
                w.snapshot(s);
                record(group, SNAPSHOT, &w.0, &mut buf);
            }
            let mut w = Writer::default();
            w.hard_state(&g.hard);
            record(group, HARD_STATE, &w.0, &mut buf);
            if !g.entries.is_empty() {
                let mut w = Writer::default();
                w.u32(u32::try_from(g.entries.len()).expect("fewer"));
                for e in &g.entries {
                    w.entry(e);
                }
                record(group, ENTRIES, &w.0, &mut buf);
            }
        }
        for &group in &self.tombstones {
            record(group, TOMBSTONE, &[], &mut buf);
        }

        record(0, END, &[], &mut buf);
        let next = self.segment + 1;
        let path = segment_path(&self.dir, next);
        let f = self.fs.open(&path, OpenMode::Create)?;
        f.set_len(0)?;
        f.write_all_at(&buf, 0)?;
        f.sync()?;
        self.fs.sync_dir(&self.dir)?;
        // Every older segment, a crash's leftovers too.
        for n in segment_numbers(self.fs.as_ref(), &self.dir)? {
            if n < next {
                self.fs.remove_file(&segment_path(&self.dir, n))?;
            }
        }
        self.fs.sync_dir(&self.dir)?;
        self.segment = next;
        self.file = f;
        self.size = buf.len() as u64;
        self.rewrite_at = self.limit.max(2 * self.size);
        self.rewrites += 1;
        Ok(())
    }

    /// Segments rewritten since opened.
    pub fn rewrites(&self) -> u64 {
        self.rewrites
    }

    /// The size of the segment being written.
    pub fn segment_size(&self) -> u64 {
        self.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Kind;
    use nucleus_platform::sim::SimFs;

    fn entry(index: Index, term: u64) -> Entry {
        Entry {
            term,
            index,
            kind: Kind::Command(vec![index as u8; 40]),
        }
    }

    fn open(fs: &SimFs, limit: u64) -> LogStore {
        LogStore::open(Arc::new(fs.clone()), Path::new("/raft"), limit).expect("opens")
    }

    /// What was synced is there after a crash, through segment rewrites;
    /// what was not is gone.
    #[test]
    fn synced_state_survives_a_crash() {
        for limit in [500, 1 << 30] {
            let fs = SimFs::new(7);
            let mut s = open(&fs, limit);
            for i in 1..=50 {
                let hs = HardState {
                    term: 1,
                    vote: Some(1),
                    commit: i - 1,
                };
                s.save(1, None, Some(hs), &[entry(i, 1)]);
                s.sync().expect("syncs");
            }
            s.save(1, None, None, &[entry(51, 1)]);
            fs.crash();
            let s = open(&fs, limit);
            let g = &s.groups()[&1];
            assert_eq!(g.last_index(), 50, "limit {limit}");
            assert_eq!(g.hard.commit, 49);
            assert_eq!(g.entries.len(), 50);
        }
    }

    /// A torn tail is cut off at recovery: its leftovers never come back
    /// behind what is written next, even a sound record among them.
    #[test]
    fn a_tombstone_outlives_crashes_and_rewrites() {
        for limit in [300, 1 << 30] {
            let fs = SimFs::new(9);
            let mut s = open(&fs, limit);
            for g in [1, 2] {
                s.save(g, None, None, &[entry(1, 1)]);
            }
            s.sync().expect("syncs");
            s.tombstone(2);
            // Not synced: the group is back after a crash.
            fs.crash();
            let mut s = open(&fs, limit);
            assert!(s.groups().contains_key(&2) && !s.is_tombstoned(2));
            s.tombstone(2);
            s.sync().expect("syncs");
            // Rewrites carry it on.
            for i in 2..=40 {
                s.save(1, None, None, &[entry(i, 1)]);
                s.sync().expect("syncs");
            }
            fs.crash();
            let s = open(&fs, limit);
            assert!(
                !s.groups().contains_key(&2) && s.is_tombstoned(2),
                "limit {limit}"
            );
            assert_eq!(s.groups()[&1].last_index(), 40);
        }
    }

    #[test]
    fn a_torn_tails_leftovers_never_come_back() {
        let fs = SimFs::new(3);
        let mut s = open(&fs, 1 << 30);
        let hs = |term| HardState {
            term,
            vote: None,
            commit: 0,
        };
        s.save(1, None, Some(hs(2)), &[]);
        s.sync().expect("syncs");
        // What a torn write may leave: a damaged record as long as a hard
        // state's, then a sound one of an older term.
        let mut tail = Vec::new();
        record(1, HARD_STATE, &[0; 24], &mut tail);
        let damaged = tail.len();
        tail.iter_mut().for_each(|b| *b = 0xFF);
        let mut w = Writer::default();
        w.hard_state(&hs(1));
        record(1, HARD_STATE, &w.0, &mut tail);
        let f = fs
            .open(&segment_path(Path::new("/raft"), 1), OpenMode::ReadWrite)
            .unwrap();
        f.write_all_at(&tail, s.segment_size()).unwrap();
        f.sync().unwrap();
        drop((f, s));
        let mut s = open(&fs, 1 << 30);
        assert_eq!(s.groups()[&1].hard.term, 2);
        // The next record exactly over the damaged one.
        let mut w = Writer::default();
        w.hard_state(&hs(3));
        let mut next = Vec::new();
        record(1, HARD_STATE, &w.0, &mut next);
        assert_eq!(next.len(), damaged);
        s.save(1, None, Some(hs(3)), &[]);
        s.sync().expect("syncs");
        drop(s);
        assert_eq!(
            open(&fs, 1 << 30).groups()[&1].hard.term,
            3,
            "a term went back"
        );
    }

    /// A round replacing entries and committing them, torn after its
    /// first record: the new entries kept, the commit not — never a
    /// commit over the entries it replaced (found by the simulator,
    /// §M20 C3: seed 1793 committed a stale entry after such a crash).
    #[test]
    fn a_torn_round_never_commits_what_it_lost() {
        let fs = SimFs::new(4);
        let mut s = open(&fs, 1 << 30);
        let e = |index, term| Entry {
            term,
            index,
            kind: crate::Kind::Noop,
        };
        let hs = |term, commit| HardState {
            term,
            vote: None,
            commit,
        };
        s.save(1, None, Some(hs(1, 1)), &[e(1, 1), e(2, 1), e(3, 1)]);
        s.sync().expect("syncs");
        let size = s.segment_size();
        // The next round: entries 2.. replaced from term 2, committed.
        s.save(1, None, Some(hs(2, 4)), &[e(2, 2), e(3, 2), e(4, 2)]);
        let round = std::mem::take(&mut s.pending);
        // Torn after its first record.
        let first = u32::from_le_bytes(round[..4].try_into().unwrap()) as usize + 8;
        assert!(first < round.len(), "two records");
        let f = fs
            .open(&segment_path(Path::new("/raft"), 1), OpenMode::ReadWrite)
            .unwrap();
        f.write_all_at(&round[..first], size).unwrap();
        f.sync().unwrap();
        drop((f, s));
        let s = open(&fs, 1 << 30);
        let g = &s.groups()[&1];
        assert_eq!(g.hard.commit, 1, "the commit kept without its entries");
        assert_eq!(g.entries.last().map(|e| (e.index, e.term)), Some((4, 2)));
    }

    /// A group forgotten (its member collected, §M20) is not refused, and
    /// keeps its term and vote — through a reopen and a rewrite, and
    /// under a member made again whose own term is not saved yet — so a
    /// member made again never votes twice in a term.
    #[test]
    fn a_forgotten_group_keeps_its_term_and_vote() {
        let fs = SimFs::new(5);
        let mut s = open(&fs, 1 << 30);
        let voted = HardState {
            term: 7,
            vote: Some(3),
            commit: 4,
        };
        s.save(1, None, Some(voted), &[entry(1, 7)]);
        s.save(2, None, Some(voted), &[entry(1, 7)]);
        s.sync().unwrap();
        s.forget(1, voted);
        s.sync().unwrap();
        let floor = HardState { commit: 0, ..voted };
        assert!(!s.groups().contains_key(&1));
        assert!(!s.is_tombstoned(1));
        assert_eq!(s.forgotten(1), Some(floor));
        drop(s);
        let mut s = open(&fs, 1 << 30);
        assert!(!s.groups().contains_key(&1));
        assert_eq!(s.forgotten(1), Some(floor));
        // Made again: entries saved, its hard state not yet.
        s.save(1, None, None, &[entry(1, 1)]);
        s.sync().unwrap();
        s.rewrite().unwrap();
        drop(s);
        let s = open(&fs, 1 << 30);
        let g = &s.groups()[&1];
        assert_eq!((g.hard.term, g.hard.vote), (7, Some(3)), "floored");
        assert_eq!(g.entries.len(), 1, "the member made again kept");
        assert_eq!(s.groups()[&2].hard, voted);
    }
}
