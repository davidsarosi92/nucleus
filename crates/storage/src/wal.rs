// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The write-ahead log: an append-only sequence of checksummed records in
//! segment files.
//!
//! # Format
//!
//! A segment is a file named after the LSN of its first byte
//! (`00000000000000000000.wal`, 20 decimal digits, so names sort by LSN).  An
//! **LSN** is a byte position in the whole log; a record's LSN is where it
//! starts.  A record is a 16-byte header and a payload (little-endian):
//!
//! | Offset | Size | Field |
//! |-------:|-----:|-------|
//! | 0  | 4 | payload length |
//! | 4  | 4 | CRC-32C of the LSN (8 bytes) followed by the payload |
//! | 8  | 8 | the record's LSN |
//!
//! Folding the LSN into the checksum means a stale record left at some
//! position by an earlier life of the file never passes for the record that
//! belongs there.
//!
//! An encrypted log (PLAN.md §M14.30 K2c; the store's page key) has a
//! 28-byte header instead: the payload length (4), the SIV tag of
//! [`crate::cipher`] in place of the CRC (16), the LSN (8); the payload
//! is encrypted, the LSN its nonce and, with the length, its associated
//! data — so a stale record fails as it does in the clear.  An
//! encrypted log's segment whose first record is valid in the clear is
//! refused ([`Error::Key`]) rather than cut off as a torn tail.  (The
//! other way round there is no telling without the key — a torn record
//! of zeros looks like a sealed one at LSN 0 —, and needs none: the
//! store opens its data file first, which refuses to open in the clear
//! when it is encrypted.)
//!
//! # Durability
//!
//! [`Wal::append`] writes a record and returns the LSN just past it; the
//! record is durable once [`Wal::sync_to`] with that LSN returns.  `sync_to`
//! is a **group commit**: one `fsync` covers every record appended so far,
//! and callers waiting for earlier LSNs return without another.
//!
//! Directory changes are ordered so that a crash can only ever lose a
//! *suffix* of the log (unsynced writes) or leave back some of the
//! segments being deleted: before a new segment is created, the previous
//! one is synced and so is the directory entry naming it; segments wholly
//! before a checkpoint are deleted together, with one directory sync
//! (§M14.20 W4) — a crash may keep any of them, and opening from the
//! checkpoint deletes again those that lie before the segment holding it.
//!
//! # Preallocated and recycled segments
//!
//! Where the file system writes over a file's blocks in place
//! ([`FileSystem::writes_in_place`](nucleus_platform::FileSystem::writes_in_place):
//! ext4, XFS, NTFS), a segment is grown ahead of its records by zeros, a
//! mebibyte at a time, and the segments a checkpoint drops are kept as
//! spares (`<20 digits>.spare`) and renamed into the next segments, as
//! many as the last checkpoint dropped (PostgreSQL's recycled segments).
//! A commit's sync then writes its block and no metadata: on ext4 4 KiB
//! and ~80 µs a small commit, against 17 KiB and ~400 µs into a file that
//! grows (PLAN.md §M14.28 L0).  A spare's old records carry older LSNs,
//! so none passes for a record at its new place.  On a copy-on-write file
//! system (APFS) an overwrite costs more than an append, and segments grow
//! as they are written and are deleted when dropped.
//!
//! # Opening
//!
//! [`Wal::open`] reads every segment.  The first record that fails its
//! checksum, is cut short, or carries the wrong LSN ends the log: in the last
//! segment that is a torn tail of writes that were never reported durable,
//! and it is cut off — or, in a preallocated segment holding anything but
//! zeros past it, the log goes on in a new segment from there, so that
//! end stays one (a crash writing in place may lose a record and keep
//! one after it; a record of the same length written over the lost one
//! would make the kept one read as the next: PLAN.md §M29 U5, as RocksDB
//! starts a new log after recovery).  A segment before the last must end
//! where the next begins, or it is corruption.  A failed `fsync` poisons
//! the log.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use nucleus_platform::{File, OpenMode, Platform};

use crate::cipher::PageCipher;
use crate::crc32c::crc32c;
use crate::error::{Error, Result};
use crate::page::PageId;

/// A record's header in the clear.
const RECORD_HEADER: u64 = 16;
/// An encrypted record's header.
const SEALED_HEADER: u64 = 28;

/// The form of a log's records: in the clear, or sealed under a key.
#[derive(Clone, Copy)]
struct Form<'c> {
    cipher: Option<&'c PageCipher>,
}

impl Form<'_> {
    fn header(self) -> u64 {
        if self.cipher.is_some() {
            SEALED_HEADER
        } else {
            RECORD_HEADER
        }
    }

    /// Where the LSN is in a header.
    fn lsn_at(self) -> usize {
        self.header() as usize - 8
    }
}

/// A preallocated segment grows ahead of its records by this much.
const GROW: u64 = 1 << 20;

/// A log sequence number: a byte position in the log.
pub type Lsn = u64;

struct Segment {
    start: Lsn,
    path: PathBuf,
    file: Arc<dyn File>,
    /// The file's length (preallocated segments: how far it is zeros or
    /// old records ahead of the log).
    len: u64,
}

struct State {
    segments: Vec<Segment>,
    /// Where the next record goes.
    end: Lsn,
    /// A segment was created whose directory entry is not yet synced.
    dir_dirty: bool,
    poisoned: bool,
    /// Dropped segments kept for reuse (preallocated segments only).
    spares: Vec<PathBuf>,
}

/// The write-ahead log.
pub struct Wal {
    platform: Arc<dyn Platform>,
    dir: PathBuf,
    segment_size: u64,
    /// Segments preallocated and recycled ([`FileSystem::writes_in_place`](nucleus_platform::FileSystem::writes_in_place)).
    in_place: bool,
    state: Mutex<State>,
    /// Serialises `fsync`s; holds the LSN known durable.
    durable: Mutex<Lsn>,
    /// Woken when `durable` moves ([`Wal::wait_durable`]).
    synced: std::sync::Condvar,
    /// The first record a reader still needs ([`Wal::hold`]): segments
    /// holding it or later records are not dropped; and what the hold
    /// file says, so it is written when it changes.
    hold: Mutex<(Option<Lsn>, Option<Lsn>)>,
    /// The key its records are sealed under, if it is encrypted — and,
    /// while the data file's pages are sealed again under a new key, the
    /// one before, a record opened under either (PLAN.md §M14.30 K3f).
    /// Replaced by [`set_cipher`](Self::set_cipher).
    cipher: std::sync::RwLock<Option<Arc<PageCipher>>>,
}

impl std::fmt::Debug for Wal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wal")
            .field("dir", &self.dir)
            .field("end", &self.end())
            .finish_non_exhaustive()
    }
}

/// The file keeping a [`Wal::hold`] across a restart, in the log's
/// directory: the LSN (8 bytes) and its CRC-32C, written at a
/// checkpoint's truncation, before anything is dropped.
const HOLD_FILE: &str = "hold";

/// The hold the log's directory keeps, if any.
fn read_hold(fs: &dyn nucleus_platform::FileSystem, dir: &Path) -> Result<Option<Lsn>> {
    let path = dir.join(HOLD_FILE);
    if !fs.exists(&path)? {
        return Ok(None);
    }
    let f = fs.open(&path, OpenMode::ReadOnly)?;
    let mut b = [0u8; 12];
    f.read_exact_at(&mut b, 0)?;
    let (lsn, sum) = b.split_at(8);
    if crc32c(lsn).to_le_bytes() != sum {
        return Err(corrupt("the log's hold file fails its checksum"));
    }
    Ok(Some(u64::from_le_bytes(lsn.try_into().unwrap())))
}

/// Writes (or, `None`, removes) the hold file, durably.
fn write_hold(fs: &dyn nucleus_platform::FileSystem, dir: &Path, hold: Option<Lsn>) -> Result<()> {
    let path = dir.join(HOLD_FILE);
    match hold {
        None => {
            if fs.exists(&path)? {
                fs.remove_file(&path)?;
            }
        }
        Some(lsn) => {
            let tmp = dir.join("hold.tmp");
            if fs.exists(&tmp)? {
                fs.remove_file(&tmp)?;
            }
            let f = fs.open(&tmp, OpenMode::CreateNew)?;
            let mut b = lsn.to_le_bytes().to_vec();
            b.extend_from_slice(&crc32c(&b).to_le_bytes());
            f.write_all_at(&b, 0)?;
            f.sync()?;
            drop(f);
            fs.rename(&tmp, &path)?;
        }
    }
    fs.sync_dir(dir)?;
    Ok(())
}

fn segment_name(start: Lsn) -> String {
    format!("{start:020}.wal")
}

fn spare_name(start: Lsn) -> String {
    format!("{start:020}.spare")
}

/// The LSN a file name of `suffix` stands for.
fn named(name: &str, suffix: &str) -> Option<Result<Lsn>> {
    let n = name.strip_suffix(suffix).filter(|n| n.len() == 20)?;
    Some(
        n.parse::<Lsn>()
            .map_err(|_| corrupt("bad segment file name")),
    )
}

fn corrupt(reason: &'static str) -> Error {
    // The log has no pages; page 0 stands for "the log".
    Error::Corrupt {
        page: PageId(0),
        reason,
    }
}

impl Wal {
    /// Opens (or creates) the log in directory `dir`, which must exist.
    /// Segments roll over at about `segment_size` bytes.
    pub fn open(platform: Arc<dyn Platform>, dir: &Path, segment_size: u64) -> Result<Self> {
        Self::open_from(platform, dir, segment_size, 0)
    }

    /// [`open`](Self::open) for a reader starting at `from` (a checkpoint's
    /// LSN): the segments before the one holding it are left over from a
    /// deletion a crash interrupted, and are deleted.
    pub fn open_from(
        platform: Arc<dyn Platform>,
        dir: &Path,
        segment_size: u64,
        from: Lsn,
    ) -> Result<Self> {
        Self::open_with(platform, dir, segment_size, from, None)
    }

    /// [`open_from`](Self::open_from), its records sealed under `cipher`
    /// if one is given (PLAN.md §M14.30 K2c).
    pub fn open_with(
        platform: Arc<dyn Platform>,
        dir: &Path,
        segment_size: u64,
        from: Lsn,
        cipher: Option<PageCipher>,
    ) -> Result<Self> {
        let form = Form {
            cipher: cipher.as_ref(),
        };
        let fs = platform.fs();
        let in_place = fs.writes_in_place();
        let mut starts = Vec::new();
        let mut spares = Vec::new();
        for name in fs.list_dir(dir)? {
            let name = name.to_string_lossy();
            if let Some(start) = named(&name, ".wal") {
                starts.push(start?);
            } else if let Some(start) = named(&name, ".spare") {
                let path = dir.join(spare_name(start?));
                if in_place {
                    spares.push(path);
                } else {
                    // Moved from a file system that writes in place.
                    fs.remove_file(&path)?;
                }
            }
        }
        starts.sort_unstable();
        // A reader's hold keeps what it has not read (§M17.5 R1).
        let held = read_hold(fs, dir)?;
        let keep_from = held.map_or(from, |h| h.min(from));
        if let Some(keep) = starts.iter().rposition(|&s| s <= keep_from)
            && keep > 0
        {
            for &start in &starts[..keep] {
                fs.remove_file(&dir.join(segment_name(start)))?;
            }
            fs.sync_dir(dir)?;
            starts.drain(..keep);
        }

        let mut segments = Vec::new();
        let mut roll = None;
        // No segment left: the log starts at the reader's start (a crash
        // lost the entry of a segment created there — before anything in
        // it was durable, as a sync makes its entry durable too).
        let mut end = starts.first().copied().unwrap_or(from);
        for (i, &start) in starts.iter().enumerate() {
            if start != end {
                return Err(corrupt("gap between log segments"));
            }
            let path = dir.join(segment_name(start));
            let file: Arc<dyn File> = Arc::from(fs.open(&path, OpenMode::ReadWrite)?);
            let valid = scan(file.as_ref(), start, form, |_, _| Ok(()))?;
            let mut len = file.size()?;
            if let Some(&next) = starts.get(i + 1) {
                // A segment before the last ends where the next begins
                // (what follows its records, if anything, is zeros or
                // older records of a recycled file).
                if start + valid != next {
                    return Err(corrupt("damaged record before the last log segment"));
                }
            } else if valid < len {
                // The torn tail.
                if !in_place {
                    file.set_len(valid)?;
                    file.sync()?;
                    len = valid;
                } else if !zeros(file.as_ref(), valid, len)? {
                    // Anything but zeros past the last record — a record
                    // torn, an older log's, or one of this log's that a
                    // crash kept while losing one before it: the log goes
                    // on in a new segment, so the record lost stays its
                    // end.  (Written over, a record of the same length
                    // there would make a later one kept from before the
                    // crash read as the next — a commit back without the
                    // ones before it: found by the simulator, PLAN.md §M29
                    // U5.  RocksDB starts a new log after recovery so.)
                    roll = Some(start + valid);
                }
            }
            end = start + valid;
            segments.push(Segment {
                start,
                path,
                file,
                len,
            });
        }
        let wal = Self {
            platform,
            dir: dir.to_path_buf(),
            segment_size: segment_size.max(form.header() + 1),
            in_place,
            state: Mutex::new(State {
                segments,
                end,
                // The entries found may not be durable (a crash can keep
                // one it never synced): the first sync makes them so —
                // else a record acknowledged could go with its segment's
                // entry at the next crash (found by the store's torn
                // crashes one after another, PLAN.md §M29 U5).
                dir_dirty: true,
                poisoned: false,
                spares,
            }),
            durable: Mutex::new(end),
            synced: std::sync::Condvar::new(),
            hold: Mutex::new((held, held)),
            cipher: std::sync::RwLock::new(cipher.map(Arc::new)),
        };
        if let Some(at) = roll {
            let mut s = wal.lock();
            let last = s.segments.last().expect("the segment rolled from");
            // What it holds is durable before the next exists (a crash
            // must not keep the new segment and lose this one's tail).
            last.file.sync()?;
            let fs = wal.platform.fs();
            if last.start == at {
                // Nothing in it: it goes, the new one in its place.
                let last = s.segments.pop().expect("the segment rolled from");
                drop(last.file);
                fs.remove_file(&last.path)?;
            }
            fs.sync_dir(&wal.dir)?;
            wal.new_segment(&mut s, at)?;
        }
        if wal.lock().segments.is_empty() {
            let mut s = wal.lock();
            wal.new_segment(&mut s, end)?;
        } else if end > from {
            // What was read past the checkpoint may be in the system's cache
            // alone: a process killed between a record's write and its sync.
            // Taken for durable, a checkpoint made of it outlived it when
            // the power went next, and the store was refused as corrupt.
            // (The segments before the last were synced as they ended.)
            let mut s = wal.lock();
            s.segments.last().expect("a segment").file.sync()?;
            wal.platform.fs().sync_dir(&wal.dir)?;
            s.dir_dirty = false;
        }
        Ok(wal)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new_segment(&self, s: &mut State, start: Lsn) -> Result<()> {
        let fs = self.platform.fs();
        let path = self.dir.join(segment_name(start));
        let file: Arc<dyn File> = match s.spares.pop() {
            Some(spare) => {
                if let Err(e) = fs.rename(&spare, &path) {
                    s.spares.push(spare);
                    return Err(e.into());
                }
                // Durable before anything is written in it: a crash must
                // not keep both names of the file (where a rename's two
                // halves survive apart), the spare's then taken again and
                // written over this segment's records — found by the
                // store's torn crashes one after another, PLAN.md §M29 U5.
                fs.sync_dir(&self.dir)?;
                Arc::from(fs.open(&path, OpenMode::ReadWrite)?)
            }
            None => Arc::from(fs.open(&path, OpenMode::CreateNew)?),
        };
        let len = file.size()?;
        s.segments.push(Segment {
            start,
            path,
            file,
            len,
        });
        s.dir_dirty = true;
        Ok(())
    }

    /// The key (and previous key) as they are now.
    fn keys(&self) -> Option<Arc<PageCipher>> {
        self.cipher
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Seals the records from now on under `cipher` — the data file's
    /// new key, holding the previous one while that one's records may
    /// still be read (K3f).  A log in the clear stays so: `None` and a
    /// key are not exchanged.
    pub fn set_cipher(&self, cipher: Option<Arc<PageCipher>>) {
        let mut slot = self.cipher.write().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() == cipher.is_some() {
            *slot = cipher;
        }
    }

    /// The bytes a record of `payload_len` bytes takes in the log: the
    /// LSN after one at `lsn` is `lsn + record_len(..)`.
    pub fn record_len(&self, payload_len: usize) -> u64 {
        let keys = self.keys();
        Form {
            cipher: keys.as_deref(),
        }
        .header()
            + payload_len as u64
    }

    /// The LSN the next record will get.
    pub fn end(&self) -> Lsn {
        self.lock().end
    }

    /// The LSN of the first record still in the log.
    pub fn start(&self) -> Lsn {
        self.lock().segments[0].start
    }

    /// Appends a record; returns the LSN just past it (pass it to
    /// [`Wal::sync_to`]).
    ///
    /// On a full disk it fails with nothing appended and the log as it
    /// was: what was written of the record is cut off again, and written
    /// over by the next (gh #81).  The spare segments go first.
    pub fn append(&self, payload: &[u8]) -> Result<Lsn> {
        let mut s = self.lock();
        match self.append_in(&mut s, payload) {
            Err(e) if e.is_no_space() && !s.spares.is_empty() => {
                drop(s);
                self.drop_spares()?;
                self.append_in(&mut self.lock(), payload)
            }
            r => r,
        }
    }

    fn append_in(&self, s: &mut State, payload: &[u8]) -> Result<Lsn> {
        if s.poisoned {
            return Err(Error::Poisoned);
        }
        let len = self.record_len(payload.len());
        let current = s.segments.last().expect("the log always has a segment");
        if s.end > current.start && s.end - current.start + len > self.segment_size {
            // Move to a new segment; the old one must be complete on disk
            // before anything in the new one can count as durable.
            // And the old segment's own directory entry must be durable
            // before the new one exists, or a crash could keep the new entry
            // and lose the old: a gap in the log.
            let file = Arc::clone(&current.file);
            let dir_dirty = s.dir_dirty;
            // (Ordering is all it needs: the sync that makes a record of
            // the new segment durable flushes these too — a barrier where
            // the platform has one, §M14.20 W4.)
            let synced = file.sync_order().and_then(|()| {
                if dir_dirty {
                    self.platform.fs().sync_dir(&self.dir)
                } else {
                    Ok(())
                }
            });
            if let Err(e) = synced {
                s.poisoned = true;
                return Err(e.into());
            }
            s.dir_dirty = false;
            let start = s.end;
            self.new_segment(s, start)?;
        }
        let lsn = s.end;
        let mut rec = Vec::with_capacity(len as usize);
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        match self.keys() {
            None => {
                rec.extend_from_slice(&record_crc(lsn, payload).to_le_bytes());
                rec.extend_from_slice(&lsn.to_le_bytes());
                rec.extend_from_slice(payload);
            }
            Some(c) => {
                rec.extend_from_slice(&[0; 16]);
                rec.extend_from_slice(&lsn.to_le_bytes());
                rec.extend_from_slice(payload);
                let tag = c.seal_record(lsn, &mut rec[SEALED_HEADER as usize..]);
                rec[4..20].copy_from_slice(&tag);
            }
        }
        let in_place = self.in_place;
        let segment_size = self.segment_size;
        let seg = s.segments.last_mut().expect("the log always has a segment");
        let at = lsn - seg.start;
        // What a failed write left past the records, given back: on a full
        // disk it may be what a checkpoint needs to write its pages.
        let cut = |to: u64| {
            let _ = seg.file.set_len(to);
        };
        if in_place && at + len > seg.len {
            // Zeros ahead of the records, so their syncs carry no length.
            let mut to = (at + len).max((seg.len + GROW).min(segment_size));
            let grow = |to| zero(seg.file.as_ref(), seg.len, to).inspect_err(|_| cut(seg.len));
            grow(to).or_else(|e| {
                // (On a full disk as many as it takes.)
                to = at + len;
                if e.is_no_space() { grow(to) } else { Err(e) }
            })?;
            seg.len = to;
        }
        (seg.file.write_all_at(&rec, at)).inspect_err(|_| {
            if !in_place {
                cut(at);
            }
        })?;
        crate::metrics::WAL_BYTES.add(len);
        s.end = lsn + len;
        Ok(s.end)
    }

    /// Returns once every record before `lsn` is durable.
    pub fn sync_to(&self, lsn: Lsn) -> Result<()> {
        let mut durable = self.durable.lock().unwrap_or_else(|e| e.into_inner());
        if *durable >= lsn {
            return Ok(());
        }
        // Everything appended so far goes in this one sync.
        let (file, end, dir_dirty) = {
            let mut s = self.lock();
            if s.poisoned {
                return Err(Error::Poisoned);
            }
            let seg = s.segments.last().expect("the log always has a segment");
            let r = (Arc::clone(&seg.file), s.end, s.dir_dirty);
            s.dir_dirty = false;
            r
        };
        let result = file.sync().and_then(|()| {
            if dir_dirty {
                self.platform.fs().sync_dir(&self.dir)
            } else {
                Ok(())
            }
        });
        if let Err(e) = result {
            self.lock().poisoned = true;
            return Err(e.into());
        }
        crate::metrics::WAL_SYNCS.inc();
        *durable = end;
        self.synced.notify_all();
        Ok(())
    }

    /// Waits until the durable LSN is past `lsn`, at most `timeout`;
    /// returns it (PLAN.md §M17.5 R1: a reader following the log).
    pub fn wait_durable(&self, lsn: Lsn, timeout: std::time::Duration) -> Lsn {
        let durable = self.durable.lock().unwrap_or_else(|e| e.into_inner());
        let (durable, _) = self
            .synced
            .wait_timeout_while(durable, timeout, |d| *d <= lsn)
            .unwrap_or_else(|e| e.into_inner());
        *durable
    }

    /// Keeps the segments holding records at or after `lsn` (`None`: as
    /// a checkpoint drops them): a reader that has not read them yet —
    /// a replica's slot (PLAN.md §M17.5 R1; PostgreSQL's replication
    /// slots).  The segment being written is always kept.
    pub fn hold(&self, lsn: Option<Lsn>) {
        self.hold.lock().unwrap_or_else(|e| e.into_inner()).0 = lsn;
    }

    /// The LSN [`hold`](Self::hold) keeps from, if any — after a restart,
    /// the one the last checkpoint kept (its file).
    pub fn held(&self) -> Option<Lsn> {
        self.hold.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    /// Calls `f(lsn, next, payload)` for each record — its LSN, the one
    /// after it, its payload — from `from` (a record
    /// boundary) up to `until` (the durable LSN at most: a record past it
    /// may still be lost), in order, while `f` returns `true`; returns
    /// the LSN after the last record read.  The log is read beside its
    /// writer and its checkpoints: the segments read must be held
    /// ([`hold`](Self::hold)), or a checkpoint may drop them —
    /// [`Error::Corrupt`] if `from` is no longer in the log.
    pub fn read(
        &self,
        from: Lsn,
        until: Lsn,
        mut f: impl FnMut(Lsn, Lsn, &[u8]) -> Result<bool>,
    ) -> Result<Lsn> {
        let until = until.min(self.durable());
        let segments: Vec<(Lsn, Arc<dyn File>)> = {
            let s = self.lock();
            s.segments
                .iter()
                .map(|g| (g.start, Arc::clone(&g.file)))
                .collect()
        };
        if segments.first().is_none_or(|g| from < g.0) {
            return Err(corrupt("the log no longer holds the records asked for"));
        }
        let keys = self.keys();
        let form = Form {
            cipher: keys.as_deref(),
        };
        let mut at = from;
        let mut i = segments.iter().rposition(|g| g.0 <= from).unwrap_or(0);
        while at < until {
            let (start, file) = &segments[i];
            let len = file.size()?;
            match record(file.as_ref(), *start, at - start, len, form)? {
                Some(payload) => {
                    let next = at + form.header() + payload.len() as u64;
                    if next > until {
                        break;
                    }
                    if !f(at, next, &payload)? {
                        return Ok(next);
                    }
                    at = next;
                }
                None => match segments.get(i + 1) {
                    Some((next, _)) if *next == at => i += 1,
                    _ => return Err(corrupt("a durable record of the log cannot be read")),
                },
            }
        }
        Ok(at)
    }

    /// The LSN known durable.
    pub fn durable(&self) -> Lsn {
        *self.durable.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Calls `f(lsn, payload)` for every record at or after `from`, in order.
    /// `from` must be a record boundary (an LSN `append` returned, or the
    /// log's start).
    pub fn replay(&self, from: Lsn, mut f: impl FnMut(Lsn, &[u8]) -> Result<()>) -> Result<()> {
        let segments: Vec<(Lsn, Arc<dyn File>)> = {
            let s = self.lock();
            s.segments
                .iter()
                .map(|g| (g.start, Arc::clone(&g.file)))
                .collect()
        };
        if from < segments[0].0 {
            return Err(corrupt("replay starts before the log"));
        }
        let keys = self.keys();
        let form = Form {
            cipher: keys.as_deref(),
        };
        for (i, (start, file)) in segments.iter().enumerate() {
            let next = segments.get(i + 1).map(|g| g.0);
            if next.is_some_and(|n| n <= from) {
                continue;
            }
            scan(file.as_ref(), *start, form, |lsn, payload| {
                if lsn >= from { f(lsn, payload) } else { Ok(()) }
            })?;
        }
        Ok(())
    }

    /// Starts a new segment at the end of the log, if the one being
    /// written holds any record, so a checkpoint after it can drop every
    /// record before (PostgreSQL's `pg_switch_wal`): what erasure needs
    /// (PLAN.md §M14.24 R2).  The old segment is synced first, as when the
    /// log moves on by itself.
    pub fn roll(&self) -> Result<()> {
        let mut s = self.lock();
        if s.poisoned {
            return Err(Error::Poisoned);
        }
        let current = s.segments.last().expect("the log always has a segment");
        if s.end == current.start {
            return Ok(());
        }
        let file = Arc::clone(&current.file);
        let dir_dirty = s.dir_dirty;
        let synced = file.sync_order().and_then(|()| {
            if dir_dirty {
                self.platform.fs().sync_dir(&self.dir)
            } else {
                Ok(())
            }
        });
        if let Err(e) = synced {
            s.poisoned = true;
            return Err(e.into());
        }
        s.dir_dirty = false;
        let start = s.end;
        self.new_segment(&mut s, start)
    }

    /// Deletes the segments kept to be written over (`in_place`).
    pub fn drop_spares(&self) -> Result<()> {
        let mut s = self.lock();
        while let Some(spare) = s.spares.last() {
            self.platform.fs().remove_file(spare)?;
            s.spares.pop();
        }
        Ok(())
    }

    /// Makes the directory entries of the segments made so far durable
    /// (a segment [`roll`](Self::roll) made is otherwise so only with
    /// its first record's sync): a checkpoint after it then starts the
    /// log at that segment even across a crash (PLAN.md §M14.30 K3f).
    pub fn sync_dir(&self) -> Result<()> {
        let mut s = self.lock();
        if s.poisoned {
            return Err(Error::Poisoned);
        }
        if s.dir_dirty {
            if let Err(e) = self.platform.fs().sync_dir(&self.dir) {
                s.poisoned = true;
                return Err(e.into());
            }
            s.dir_dirty = false;
        }
        Ok(())
    }

    /// Deletes the segments that hold only records before `lsn`.  The
    /// segment being written is always kept.
    pub fn truncate_before(&self, lsn: Lsn) -> Result<()> {
        self.truncate(lsn, false).map(|_| ())
    }

    /// [`truncate_before`](Self::truncate_before), the dropped segments —
    /// and every spare — overwritten with zeros and synced before they
    /// are deleted or kept as spares, so none of their records stays in a
    /// file of the log (PLAN.md §M14.24 R2).  On a file system that writes
    /// in place; on one that copies on write (APFS) the old blocks are the
    /// file system's.  The bytes zeroed.
    pub fn truncate_before_zeroed(&self, lsn: Lsn) -> Result<u64> {
        self.truncate(lsn, true)
    }

    fn truncate(&self, lsn: Lsn, zeroed: bool) -> Result<u64> {
        let fs = self.platform.fs();
        // The hold, durable before anything it keeps could be dropped: a
        // restart keeps it too.
        let lsn = {
            let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
            if hold.0 != hold.1 {
                write_hold(fs, &self.dir, hold.0)?;
                hold.1 = hold.0;
            }
            hold.0.map_or(lsn, |h| h.min(lsn))
        };
        // The segment holding `lsn` may be new, its directory entry not yet
        // durable: it must be before any older one leaves, or a crash could
        // keep an older segment and lose it — a log ending before the
        // checkpoint.
        if self.lock().segments.get(1).is_some_and(|g| g.start <= lsn) {
            fs.sync_dir(&self.dir)?;
        }
        let mut s = self.lock();
        let mut doomed = Vec::new();
        while s.segments.len() > 1 && s.segments[1].start <= lsn {
            doomed.push(s.segments.remove(0));
        }
        let mut wiped = 0;
        if zeroed {
            for seg in &doomed {
                let len = seg.file.size()?;
                zero(seg.file.as_ref(), 0, len)?;
                seg.file.sync()?;
                wiped += len;
            }
            for spare in &s.spares {
                let file = fs.open(spare, OpenMode::ReadWrite)?;
                let len = file.size()?;
                zero(file.as_ref(), 0, len)?;
                file.sync()?;
                wiped += len;
            }
        }
        if doomed.is_empty() {
            return Ok(wiped);
        }
        // All, then one directory sync: a crash may keep any of them (an
        // unsynced directory's changes survive in any combination), and
        // opening from the checkpoint deletes them again (`open_from`).
        // Preallocated, as many are kept as spares as this checkpoint
        // dropped — what the next will need — and the rest deleted.  (The
        // state lock is held: a new segment may not take a spare whose
        // rename is still to come.)
        let keep = if self.in_place { doomed.len() } else { 0 };
        for seg in doomed {
            if s.spares.len() < keep {
                let spare = self.dir.join(spare_name(seg.start));
                fs.rename(&seg.path, &spare)?;
                s.spares.push(spare);
            } else {
                fs.remove_file(&seg.path)?;
            }
        }
        while s.spares.len() > keep {
            let spare = s.spares.remove(0);
            fs.remove_file(&spare)?;
        }
        drop(s);
        fs.sync_dir(&self.dir)?;
        Ok(wiped)
    }

    /// Bytes in the log (all segments).
    pub fn size(&self) -> u64 {
        let s = self.lock();
        s.end - s.segments[0].start
    }
}

/// Whether `from..to` of `file` is zeros alone (read up to the first
/// byte that is not).
fn zeros(file: &dyn File, from: u64, to: u64) -> Result<bool> {
    let mut buf = vec![0u8; (to - from).min(64 << 10) as usize];
    let mut at = from;
    while at < to {
        let want = (to - at).min(buf.len() as u64) as usize;
        let n = file.read_at(&mut buf[..want], at)?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        at += n as u64;
    }
    Ok(true)
}

/// Writes zeros over `from..to`.
pub(crate) fn zero(file: &dyn File, from: u64, to: u64) -> Result<()> {
    let zeros = vec![0u8; (to - from).min(GROW) as usize];
    let mut at = from;
    while at < to {
        let n = (to - at).min(GROW) as usize;
        file.write_all_at(&zeros[..n], at)?;
        at += n as u64;
    }
    Ok(())
}

fn record_crc(lsn: Lsn, payload: &[u8]) -> u32 {
    let mut buf = Vec::with_capacity(8 + payload.len());
    buf.extend_from_slice(&lsn.to_le_bytes());
    buf.extend_from_slice(payload);
    crc32c(&buf)
}

/// The record at `off` of the segment starting at `start`, read in
/// `form`: its payload, if it is whole and valid there.
fn record(file: &dyn File, start: Lsn, off: u64, len: u64, form: Form) -> Result<Option<Vec<u8>>> {
    let h = form.header();
    let mut header = [0u8; SEALED_HEADER as usize];
    let header = &mut header[..h as usize];
    if off + h > len {
        return Ok(None);
    }
    file.read_exact_at(header, off)?;
    let plen = u32::from_le_bytes(header[0..4].try_into().unwrap()) as u64;
    let l = form.lsn_at();
    let lsn = u64::from_le_bytes(header[l..l + 8].try_into().unwrap());
    if lsn != start + off || off + h + plen > len {
        return Ok(None);
    }
    let mut payload = vec![0u8; plen as usize];
    file.read_exact_at(&mut payload, off + h)?;
    let valid = match form.cipher {
        None => record_crc(lsn, &payload) == u32::from_le_bytes(header[4..8].try_into().unwrap()),
        Some(c) => c.open_record(lsn, &mut payload, header[4..20].try_into().unwrap()),
    };
    Ok(valid.then_some(payload))
}

/// Reads the valid records of the segment starting at `start`, calling `f`
/// for each; returns the length of the valid prefix.  A segment whose
/// first record is not valid sealed but is in the clear — a log in the
/// clear opened with a key — is refused.
fn scan(
    file: &dyn File,
    start: Lsn,
    form: Form,
    mut f: impl FnMut(Lsn, &[u8]) -> Result<()>,
) -> Result<u64> {
    let len = file.size()?;
    let mut off = 0u64;
    while let Some(payload) = record(file, start, off, len, form)? {
        f(start + off, &payload)?;
        off += form.header() + payload.len() as u64;
    }
    if off == 0
        && form.cipher.is_some()
        && record(file, start, 0, len, Form { cipher: None })?.is_some()
    {
        return Err(Error::Key(
            crate::KeyProblem::Other,
            "the log is in the clear, the database encrypted".into(),
        ));
    }
    Ok(off)
}
