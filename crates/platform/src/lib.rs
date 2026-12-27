// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The platform layer: every way nucleus touches the outside world.
//!
//! File I/O, time and randomness are reachable **only** through the traits in
//! this crate (PLAN.md, principle 4).  Three implementations exist:
//!
//! - [`real::RealPlatform`] — the operating system (POSIX and Windows).
//! - [`memory::MemoryPlatform`] — files in memory, the machine's clock: a
//!   database in memory (`:memory:` in the embedded editions, §M14.23).
//! - [`sim::SimPlatform`] — an in-memory simulation that is deterministic from
//!   a seed and injects faults: I/O errors, lost `fsync`s, and crashes that
//!   drop or tear everything not yet made durable.
//!
//! Code above this layer must not tell the two apart.  The conformance tests
//! in `tests/conformance.rs` run the same assertions against both.
//!
//! # Durability model
//!
//! A write is visible to readers at once but **durable only after
//! [`File::sync`]**.  A newly created, removed or renamed directory entry is
//! durable only after [`FileSystem::sync_dir`] on its parent directory.  The
//! simulation enforces exactly this, so code that forgets a sync loses data in
//! tests rather than in production.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

pub mod beside;
pub mod harness;
pub mod memory;
pub mod metrics;
pub mod net;
pub mod real;
mod rng;
pub mod sim;
pub mod slots;
pub mod stack;
pub mod terminal;
pub mod trace;

pub use rng::SplitMix64;

/// A line to standard error that never fails: `eprintln!` panics when
/// stderr is gone (a pipe its reader closed, a terminal that went away),
/// and a server's log line must not take the server down with it.  Same
/// arguments as `eprintln!`.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        $crate::log_line(::std::format_args!($($arg)*));
    }};
}

/// A log file, once [`log_to_file`] names one: where a service runs with
/// no standard error a system keeps (Windows, launchd; PLAN.md §M14.35).
struct LogFile {
    path: std::path::PathBuf,
    file: std::fs::File,
    written: u64,
    rotate: u64,
}

static LOG_FILE: std::sync::OnceLock<std::sync::Mutex<LogFile>> = std::sync::OnceLock::new();

/// A log file grown past this is moved to `<file>.1` (the one before it
/// dropped) and a new one begun: a service's log never fills its disk.
pub const LOG_ROTATE_BYTES: u64 = 64 << 20;

/// The log's lines appended to `path` from now on, each with its time
/// (UTC), instead of standard error; moved aside past
/// [`LOG_ROTATE_BYTES`].  Once per process.
pub fn log_to_file(path: &Path) -> io::Result<()> {
    log_to_file_rotating(path, LOG_ROTATE_BYTES)
}

/// [`log_to_file`], moved aside past `rotate` bytes.
pub fn log_to_file_rotating(path: &Path, rotate: u64) -> io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let written = file.metadata()?.len();
    LOG_FILE
        .set(std::sync::Mutex::new(LogFile {
            path: path.to_path_buf(),
            file,
            written,
            rotate,
        }))
        .map_err(|_| io::Error::other("the log file is named once"))
}

/// [`log!`]'s line: to the log file if one is named, else to standard
/// error; never failing.
#[doc(hidden)]
pub fn log_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let Some(f) = LOG_FILE.get() else {
        let _ = writeln!(io::stderr().lock(), "{args}");
        return;
    };
    let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let line = format!("{} {args}\n", utc(now));
    if f.written + line.len() as u64 > f.rotate && f.written > 0 {
        let old = f.path.with_extension(match f.path.extension() {
            Some(e) => format!("{}.1", e.to_string_lossy()),
            None => "1".into(),
        });
        let _ = std::fs::rename(&f.path, &old);
        if let Ok(new) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&f.path)
        {
            f.file = new;
            f.written = 0;
        }
    }
    if f.file.write_all(line.as_bytes()).is_ok() {
        f.written += line.len() as u64;
    }
}

/// A time since the epoch as `2026-12-12T18:04:05.123Z`.
#[doc(hidden)]
pub fn utc(d: Duration) -> String {
    let secs = d.as_secs() as i64;
    // Days to a civil date (Howard Hinnant's algorithm, as
    // nucleus_sql::datetime has it).
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let s = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

/// The stack of a thread that runs statements — a session's, a parallel
/// query's workers': enough for the deepest statement the SQL parser lets
/// through (`nucleus_sql::parser::MAX_NESTING`; measured at about 6 MB in a
/// release build, under 16 MB in the tests' (`opt-level = 1`)).  Without
/// any optimization a level takes several times that, and one statement
/// would overflow the stack, which ends the process: there it is 128 MB.
/// Only what is used is committed.  (WebAssembly runs statements on its one thread, its stack
/// set where it is linked: `drivers/js/wasm/build.sh`.)
pub const SESSION_STACK: usize = if cfg!(target_pointer_width = "32") {
    8 << 20
} else if cfg!(debug_assertions) {
    128 << 20
} else {
    RELEASE_STACK
};

/// [`SESSION_STACK`] in a release build on a 64-bit platform: what the
/// tests hold the deepest statement to.
pub const RELEASE_STACK: usize = 16 << 20;

/// A thread with [`SESSION_STACK`], named `name`.
pub fn session_thread(name: impl Into<String>) -> std::thread::Builder {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(SESSION_STACK)
}

/// The system's directory for temporary files — `/tmp` on WASI, which has
/// none of its own (its runner maps one, `scripts/wasi-run.mjs`).
pub fn temp_dir() -> std::path::PathBuf {
    if cfg!(target_os = "wasi") {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

/// This process's id — 0 on WASI, which has none (a run there has a
/// temporary directory of its own).
pub fn process_id() -> u32 {
    if cfg!(target_os = "wasi") {
        0
    } else {
        std::process::id()
    }
}

/// How far a real file system's [`File::sync`] goes (PLAN.md D17).
///
/// - `Ordered` (the default): the writes before a sync reach the drive
///   before any after it — on macOS `fcntl(F_BARRIERFSYNC)` — so the files
///   are never left inconsistent, and a crash of the process or the
///   operating system loses nothing synced; a power loss may lose the last
///   syncs (the drive's cache is not flushed).  PostgreSQL's and SQLite's
///   defaults on macOS are of this kind.
/// - `Full`: each sync flushes the drive's cache too (`F_FULLFSYNC` on
///   macOS), so what was synced survives a power loss.
///
/// Where the operating system has no cheaper ordering (Linux's `fsync`,
/// Windows' `FlushFileBuffers`) both are the full sync.  The simulation's
/// sync is always the full one: a power loss under `Ordered` leaves the
/// files as a crash before the last syncs would, which it tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyncPolicy {
    /// Ordered writes; the drive's cache not flushed.
    #[default]
    Ordered,
    /// The drive's cache flushed at each sync.
    Full,
}

/// One environment: a file system, a clock and a source of randomness.
pub trait Platform: Send + Sync {
    /// The file system.
    fn fs(&self) -> &dyn FileSystem;
    /// The clock.
    fn clock(&self) -> &dyn Clock;
    /// The source of randomness (not cryptographic).
    fn rng(&self) -> &dyn Rng;
    /// How many threads work can usefully run on at once (the CPUs the
    /// process may use); 1 by default — and in the simulation, so its runs
    /// stay single-threaded unless a test asks for more.
    fn parallelism(&self) -> usize {
        1
    }
}

/// How [`FileSystem::open`] opens a file.  Every mode except `ReadOnly`
/// allows writing; none truncates (use [`File::set_len`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Read an existing file.
    ReadOnly,
    /// Read and write an existing file.
    ReadWrite,
    /// Read and write, creating the file if it does not exist.
    Create,
    /// Read and write a new file; fails with `AlreadyExists` if it exists.
    CreateNew,
}

/// A file system: files and directories under paths.
pub trait FileSystem: Send + Sync {
    /// Opens the file at `path`.  The parent directory must exist.
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn File>>;

    /// Removes the file at `path`.  Durable after `sync_dir` of its parent.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Renames the file `from` to `to`, atomically replacing `to` if it
    /// exists.  Durable after `sync_dir` of both parents.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Creates the directory `path` and any missing ancestors.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Removes the empty directory `path`.  Durable after `sync_dir` of
    /// its parent.
    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{}: this file system removes no directory", path.display()),
        ))
    }

    /// The names of the entries in the directory `path`, sorted.
    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>>;

    /// Whether anything exists at `path`.
    fn exists(&self, path: &Path) -> io::Result<bool>;

    /// Makes the entries of directory `path` (creations, removals, renames)
    /// durable.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;

    /// Whether writing over blocks a file already has costs less to make
    /// durable than writing past its end: true where blocks are
    /// overwritten in place (ext4, XFS, NTFS), so a sync of such a write
    /// carries no metadata; false on a copy-on-write file system (APFS),
    /// where an overwrite allocates as an append does and costs more
    /// metadata besides.  The WAL preallocates and recycles its segments
    /// only where it is true (PLAN.md §M14.28 L0).
    fn writes_in_place(&self) -> bool {
        true
    }

    /// Makes `to` (which must not exist) a copy of the file `from` that
    /// shares its blocks until either is written, where the file system
    /// can: APFS's `clonefile`, Btrfs's and XFS's reflinks (`FICLONE`).
    /// `Ok(false)` where it cannot — nothing made, copy it instead.
    fn clone_file(&self, from: &Path, to: &Path) -> io::Result<bool> {
        let _ = (from, to);
        Ok(false)
    }

    /// Whether the directory `dir` has nothing beside it to keep files in:
    /// it is a volume of its own, or what is beside it is not this
    /// process's to write ([`beside`]).
    fn kept_apart(&self, dir: &Path) -> bool {
        let _ = dir;
        false
    }

    /// The bytes this process may still write on the volume of `path`,
    /// where the system says (`None`: not known).
    fn free_space(&self, path: &Path) -> io::Result<Option<u64>> {
        let _ = path;
        Ok(None)
    }

    /// Takes an exclusive lock named by the file at `path` (created if
    /// missing; its contents are not used), held until the returned guard
    /// is dropped.  It excludes other processes and other locks of this
    /// one; if someone holds it, fails at once with `WouldBlock`.  A crash
    /// releases it, as the end of a process does.
    fn lock(&self, path: &Path) -> io::Result<Box<dyn Lock>>;
}

/// A held lock (see [`FileSystem::lock`]); dropping it releases the lock.
pub trait Lock: Send + Sync {
    /// Whether the file the lock is on is still the one at its path:
    /// false once that file, or the directory it is in, was removed,
    /// moved away or replaced.  What lives at the path then is someone
    /// else's — another store made there — and the holder must not touch
    /// it.  True where that cannot be told: off Unix (Windows will not
    /// move or remove a directory with files open in it; WASI's std has
    /// no stable file identity).
    fn still_here(&self) -> io::Result<bool> {
        Ok(true)
    }
}

/// An open file, addressed by offset (there is no cursor).  All methods take
/// `&self`, so one handle can be shared between threads.
pub trait File: Send + Sync {
    /// Reads into `buf` from `offset`; returns the bytes read, 0 at or past
    /// the end of the file.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// Writes `buf` at `offset`, extending the file (with zeros in any gap)
    /// if needed; returns the bytes written.
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize>;

    /// Makes every write and length change so far durable — all the way to
    /// stable storage, not just to the OS or the drive cache.
    ///
    /// **If this fails, the unsynced writes must be treated as lost**, even if
    /// a later call succeeds: some kernels mark the failed pages clean and
    /// never write them (the PostgreSQL "fsyncgate" lesson).  The simulation
    /// behaves that way.
    fn sync(&self) -> io::Result<()>;

    /// Orders the writes so far before any later one, whatever the
    /// [`SyncPolicy`]: what a sync is needed for when a later full sync
    /// makes everything durable anyway (a segment's records before the
    /// next's; a commit's pages before its header).  On macOS
    /// `fcntl(F_BARRIERFSYNC)`; where there is no cheaper ordering, and by
    /// default, [`sync`](Self::sync).  Failure is as `sync`'s.
    fn sync_order(&self) -> io::Result<()> {
        self.sync()
    }

    /// The current length of the file in bytes.
    fn size(&self) -> io::Result<u64>;

    /// Truncates or extends (with zeros) the file to `len` bytes.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Reads exactly `buf.len()` bytes from `offset`, or fails with
    /// `UnexpectedEof`.
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Writes all of `buf` at `offset`.
    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.write_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// A clock.
pub trait Clock: Send + Sync {
    /// Monotonic time since an arbitrary origin fixed when the platform was
    /// created.  Never decreases.
    fn now(&self) -> Duration;

    /// Wall-clock time.  May jump; never use it to measure intervals.
    fn wall(&self) -> SystemTime;

    /// Waits for `d` — at least `d` by [`Clock::now`].  The simulated
    /// clock advances by `d` at once, and waits in real time only up to
    /// `sim::SIM_SLEEP_CAP`.
    fn sleep(&self, d: Duration);
}

/// A source of randomness.  **Not cryptographic.**
pub trait Rng: Send + Sync {
    /// A uniformly distributed 64-bit value.
    fn next_u64(&self) -> u64;

    /// A uniformly distributed value in `0..bound`.  Panics if `bound` is 0.
    fn below(&self, bound: u64) -> u64 {
        assert!(bound > 0, "Rng::below(0)");
        ((u128::from(self.next_u64()) * u128::from(bound)) >> 64) as u64
    }

    /// `true` with probability `ppm` per million.
    fn chance_ppm(&self, ppm: u32) -> bool {
        self.below(1_000_000) < u64::from(ppm)
    }

    /// Fills `buf` with random bytes.
    fn fill_bytes(&self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    /// Fills `buf` with bytes nobody can predict (for UUIDs, tokens): the
    /// operating system's generator on the real platform; in the
    /// simulation they come from its seed, like all its randomness.
    fn fill_unpredictable(&self, buf: &mut [u8]) {
        self.fill_bytes(buf);
    }
}
