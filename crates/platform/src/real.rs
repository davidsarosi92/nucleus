// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The operating system as a [`Platform`].
//!
//! Built on `std` only, which already does the right thing per OS:
//!
//! - **Durability.**  [`File::sync`] is `std::fs::File::sync_data`:
//!   `fdatasync` on Linux and d-os (a length change made durable, the times
//!   left — PostgreSQL's and SQLite's choice there), `fcntl(F_FULLFSYNC)`
//!   on macOS (plain `fsync` there does not flush the drive cache),
//!   `FlushFileBuffers` on Windows — under
//!   [`SyncPolicy::Ordered`] (the default) on macOS
//!   `fcntl(F_BARRIERFSYNC)` instead: ordered writes, the drive's cache not
//!   flushed.  That call and [`physical_memory`]'s on macOS are the
//!   crate's only unsafe code (`std` offers neither), allowed where they
//!   are made.
//! - **Positional I/O.**  `pread`/`pwrite` on POSIX; on Windows
//!   `ReadFile`/`WriteFile` with the offset in an `OVERLAPPED`.
//! - **Atomic replace.**  `rename` on POSIX; on Windows `std` uses
//!   `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` or its POSIX-semantics successor.
//! - **Directory sync.**  On POSIX the directory is opened and `fsync`ed.  On
//!   Windows a directory cannot be opened as a file, and NTFS journals its
//!   metadata, so [`FileSystem::sync_dir`] does nothing there.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crate::{Clock, File, FileSystem, OpenMode, Platform, Rng, SplitMix64, SyncPolicy};

/// The operating system: real files, the real clock, randomness seeded from
/// the OS.
#[derive(Debug)]
pub struct RealPlatform {
    fs: RealFs,
    clock: RealClock,
    rng: OsRng,
    /// [`Platform::parallelism`], asked of the OS once (a system call
    /// each time otherwise, and statements ask).
    parallelism: usize,
}

/// Fast randomness (seeded from the operating system once), and the
/// operating system's generator where it must be unpredictable.
#[derive(Debug)]
struct OsRng(SplitMix64);

impl Rng for OsRng {
    fn next_u64(&self) -> u64 {
        self.0.next_u64()
    }
    fn fill_unpredictable(&self, buf: &mut [u8]) {
        if getrandom::fill(buf).is_err() {
            // No OS generator: still random, though not unpredictable.
            self.fill_bytes(buf);
        }
    }
}

impl RealPlatform {
    /// Creates the platform.  Fails only if the OS refuses to provide a
    /// random seed.
    pub fn new() -> io::Result<Self> {
        Self::with_sync(SyncPolicy::default())
    }

    /// [`new`](Self::new), its files synced as `sync` says.
    pub fn with_sync(sync: SyncPolicy) -> io::Result<Self> {
        let seed = getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self {
            fs: RealFs { sync },
            clock: RealClock {
                origin: Instant::now(),
            },
            rng: OsRng(SplitMix64::new(seed)),
            parallelism: std::thread::available_parallelism().map_or(1, usize::from),
        })
    }
}

impl Platform for RealPlatform {
    fn fs(&self) -> &dyn FileSystem {
        &self.fs
    }
    fn clock(&self) -> &dyn Clock {
        &self.clock
    }
    fn rng(&self) -> &dyn Rng {
        &self.rng
    }

    fn parallelism(&self) -> usize {
        self.parallelism
    }
}

/// The OS file system, its files synced as [`SyncPolicy`] says.
#[derive(Debug)]
pub struct RealFs {
    sync: SyncPolicy,
}

impl RealFs {
    /// The OS file system, its files synced as `sync` says.
    pub fn new(sync: SyncPolicy) -> Self {
        Self { sync }
    }
}

/// A lock held through the OS (`flock` / `LockFileEx`) on an open file.
struct RealLock {
    file: fs::File,
    path: std::path::PathBuf,
}

impl crate::Lock for RealLock {
    fn still_here(&self) -> io::Result<bool> {
        same_file(&self.file, &self.path)
    }
}

/// Whether `file` is the file at `path` (on Unix the same device and
/// inode; elsewhere, that one is there at all).
fn same_file(file: &fs::File, path: &Path) -> io::Result<bool> {
    let now = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = file.metadata()?;
        Ok(now.dev() == held.dev() && now.ino() == held.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (file, now);
        Ok(true)
    }
}

/// A lock held in this process alone, where the system has none.
struct ProcessLock {
    path: std::path::PathBuf,
    file: fs::File,
}

fn process_locks() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    static L: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>> =
        std::sync::OnceLock::new();
    L.get_or_init(Default::default)
}

impl ProcessLock {
    fn take(path: &Path, file: fs::File) -> io::Result<Box<dyn crate::Lock>> {
        let mut held = process_locks().lock().unwrap_or_else(|e| e.into_inner());
        if !held.insert(path.to_path_buf()) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked", path.display()),
            ));
        }
        Ok(Box::new(ProcessLock {
            path: path.to_path_buf(),
            file,
        }))
    }
}

impl crate::Lock for ProcessLock {
    fn still_here(&self) -> io::Result<bool> {
        same_file(&self.file, &self.path)
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        process_locks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

impl FileSystem for RealFs {
    fn lock(&self, path: &Path) -> io::Result<Box<dyn crate::Lock>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(RealLock {
                file,
                path: path.to_path_buf(),
            })),
            Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked by another process", path.display()),
            )),
            // No file locks (WASI): a lock within the process, which is the
            // only one there (PLAN.md §M14.23).
            Err(fs::TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {
                ProcessLock::take(path, file)
            }
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn File>> {
        let mut o = fs::OpenOptions::new();
        o.read(true);
        match mode {
            OpenMode::ReadOnly => {}
            OpenMode::ReadWrite => {
                o.write(true);
            }
            OpenMode::Create => {
                o.write(true).create(true);
            }
            OpenMode::CreateNew => {
                o.write(true).create_new(true);
            }
        }
        let file = o.open(path)?;
        if file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", path.display()),
            ));
        }
        Ok(Box::new(RealFile {
            file,
            sync: self.sync,
        }))
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let mut names = fs::read_dir(path)
            .map_err(|e| {
                // A file: not a directory, whatever the OS called it (the
                // kind every file system here gives, PLAN.md §M29 U6).
                if e.kind() != io::ErrorKind::NotADirectory
                    && fs::metadata(path).is_ok_and(|m| m.is_file())
                {
                    io::Error::new(io::ErrorKind::NotADirectory, e)
                } else {
                    e
                }
            })?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }

    #[cfg(unix)]
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let dir = fs::File::open(path)?;
        #[cfg(target_vendor = "apple")]
        return sync_file(&dir, self.sync);
        // A directory's entries by the full `fsync`, as PostgreSQL syncs
        // them: `fdatasync`'s "data" of a directory is not specified.
        #[cfg(not(target_vendor = "apple"))]
        dir.sync_all()
    }

    fn clone_file(&self, from: &Path, to: &Path) -> io::Result<bool> {
        clone_file(from, to)
    }

    fn kept_apart(&self, dir: &Path) -> bool {
        let up = match dir.parent() {
            None => return true,
            Some(p) if p.as_os_str().is_empty() => Path::new("."),
            Some(p) => p,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let volume = |p| fs::metadata(p).map(|m| m.dev());
            if let (Ok(a), Ok(b)) = (volume(dir), volume(up))
                && a != b
            {
                return true;
            }
        }
        // Tried, as only that says it whatever grants or refuses it.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let probe = up.join(format!(".nucleus-probe-{}-{n}", std::process::id()));
        let made = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe);
        match made {
            Ok(f) => {
                drop(f);
                let _ = fs::remove_file(&probe);
                false
            }
            Err(e) => matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ),
        }
    }

    fn free_space(&self, path: &Path) -> io::Result<Option<u64>> {
        free_space(path)
    }

    fn writes_in_place(&self) -> bool {
        // APFS writes a changed block elsewhere (copy-on-write): measured,
        // an overwrite synced costs it 16 KiB, an append 10–11 (§M14.28 L0).
        !cfg!(target_vendor = "apple")
    }

    #[cfg(not(unix))]
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        // See the module documentation: nothing to do, but the directory
        // must exist, as on POSIX.
        if fs::metadata(path)?.is_dir() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", path.display()),
            ))
        }
    }
}

#[derive(Debug)]
struct RealFile {
    file: fs::File,
    sync: SyncPolicy,
}

/// Syncs `file` as `policy` says ([`SyncPolicy`]).
fn sync_file(file: &fs::File, policy: SyncPolicy) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    if policy == SyncPolicy::Ordered {
        return barrier_sync(file);
    }
    let _ = policy;
    file.sync_data()
}

/// `clonefile(2)`: a copy sharing the file's blocks (APFS); `Ok(false)`
/// where the volume cannot (`ENOTSUP`) or `to` is on another (`EXDEV`).
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn clone_file(from: &Path, to: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn clonefile(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, flags: u32)
        -> i32;
    }
    let src = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let dst = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: two NUL-terminated paths that live through the call.
    if unsafe { clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // ENOTSUP, EXDEV.
        Some(45 | 18) => Ok(false),
        _ => Err(e),
    }
}

/// `ioctl(FICLONE)`: a reflink (Btrfs, XFS); `Ok(false)` where the file
/// system cannot (the new file removed again).
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn clone_file(from: &Path, to: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    #[cfg(target_env = "musl")]
    type Request = i32;
    #[cfg(not(target_env = "musl"))]
    type Request = std::ffi::c_ulong;
    unsafe extern "C" {
        fn ioctl(fd: i32, request: Request, ...) -> i32;
    }
    /// `_IOW(0x94, 9, int)`, from `<linux/fs.h>`.
    const FICLONE: Request = 0x4004_9409;
    let src = fs::File::open(from)?;
    let dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    // SAFETY: two descriptors the files own and keep open for the call;
    // FICLONE takes the source's descriptor as its argument.
    if unsafe { ioctl(dst.as_raw_fd(), FICLONE, src.as_raw_fd()) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    drop(dst);
    fs::remove_file(to)?;
    match e.raw_os_error() {
        // EOPNOTSUPP, EXDEV, EINVAL, ENOTTY, EPERM: not here.
        Some(95 | 18 | 22 | 25 | 1) => Ok(false),
        _ => Err(e),
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn clone_file(_from: &Path, _to: &Path) -> io::Result<bool> {
    Ok(false)
}

/// `statfs(2)` (the 64-bit form): the blocks free to this user times their
/// size.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn free_space(path: &Path) -> io::Result<Option<u64>> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
        fn statfs(path: *const std::ffi::c_char, buf: *mut u64) -> i32;
    }
    let p = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // `struct statfs` is 2,168 bytes: `f_bsize` (u32) at 0, `f_bavail`
    // (u64) at 24.
    let mut buf = [0u64; 512];
    // SAFETY: a NUL-terminated path; `buf` is larger than the struct and
    // aligned for it.
    if unsafe { statfs(p.as_ptr(), buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let bsize = buf[0] & 0xFFFF_FFFF;
    Ok(Some(bsize.saturating_mul(buf[3])))
}

/// `statvfs(3)`: the blocks free to this user times the fragment size —
/// 64-bit Linux, and musl's 32-bit layout (`fsblkcnt_t` 64 bits there).
#[cfg(all(
    target_os = "linux",
    any(target_pointer_width = "64", target_env = "musl")
))]
#[allow(unsafe_code)]
fn free_space(path: &Path) -> io::Result<Option<u64>> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut u64) -> i32;
    }
    let p = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut buf = [0u64; 64];
    // SAFETY: a NUL-terminated path; `buf` (512 bytes) is larger than
    // `struct statvfs` and aligned for it.
    if unsafe { statvfs(p.as_ptr(), buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // 64-bit: f_bsize, f_frsize, f_blocks, f_bfree, f_bavail, 8 bytes each.
    // 32-bit musl: f_bsize, f_frsize 4 bytes each, then the counts 8 each.
    let (frsize, avail) = if cfg!(target_pointer_width = "64") {
        (buf[1], buf[4])
    } else {
        (buf[0] >> 32, buf[3])
    };
    Ok(Some(frsize.saturating_mul(avail)))
}

/// `GetDiskFreeSpaceExW`: the bytes free to this caller.
#[cfg(windows)]
#[allow(unsafe_code)]
fn free_space(path: &Path) -> io::Result<Option<u64>> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: a NUL-terminated wide path and three u64s that live through
    // the call.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &raw mut avail, &raw mut total, &raw mut free) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(avail))
}

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    all(
        target_os = "linux",
        any(target_pointer_width = "64", target_env = "musl")
    )
)))]
fn free_space(_path: &Path) -> io::Result<Option<u64>> {
    Ok(None)
}

/// The memory this process may use, in bytes, where the operating system
/// says: the machine's (`hw.memsize` on macOS, `MemTotal` on Linux), or a
/// container's limit below it (cgroup v2's `memory.max`, v1's
/// `memory.limit_in_bytes`) — what DuckDB sizes its `memory_limit` by.
/// `None` elsewhere, or where it cannot be read.
pub fn physical_memory() -> Option<u64> {
    let machine = machine_memory()?;
    Some(cgroup_limit().map_or(machine, |l| l.min(machine)))
}

#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn machine_memory() -> Option<u64> {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            old: *mut std::ffi::c_void,
            oldlen: *mut usize,
            new: *mut std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let mut bytes = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: a NUL-terminated name; `old` points at `len` writable bytes
    // that live through the call; nothing is set (`new` null, 0 long).
    let r = unsafe {
        sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && len == std::mem::size_of::<u64>() && bytes > 0).then_some(bytes)
}

#[cfg(not(target_vendor = "apple"))]
fn machine_memory() -> Option<u64> {
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024).filter(|&b| b > 0)
}

/// A container's memory limit (cgroup v2, then v1), if one is set.
fn cgroup_limit() -> Option<u64> {
    [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .filter_map(|p| fs::read_to_string(p).ok())
    // "max" (v2) or a page-rounded i64::MAX (v1): no limit.
    .filter_map(|s| s.trim().parse::<u64>().ok())
    .find(|&b| b > 0 && b < 1 << 60)
}

/// `fcntl(F_BARRIERFSYNC)`: the file's writes so far reach the drive before
/// any later one, without flushing the drive's cache.  A file system that
/// does not support it gets the full sync (as SQLite does).
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn barrier_sync(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    /// From `<sys/fcntl.h>`.
    const F_BARRIERFSYNC: i32 = 85;
    // SAFETY: a command without an argument, on a descriptor `file` owns
    // and keeps open for the call.
    if unsafe { fcntl(file.as_raw_fd(), F_BARRIERFSYNC) } == -1 {
        return file.sync_all();
    }
    Ok(())
}

impl File for RealFile {
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        // std already turns ERROR_HANDLE_EOF (reading at or past the end)
        // into Ok(0), as on POSIX.
        std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
    }

    /// WASI (the embedded edition in WebAssembly, PLAN.md §M14.23): a
    /// seek and a read — one thread, so nothing comes between them.
    #[cfg(target_os = "wasi")]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }

    #[cfg(target_os = "wasi")]
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))?;
        f.write(buf)
    }

    #[cfg(unix)]
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(&self.file, buf, offset)
    }

    #[cfg(windows)]
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(&self.file, buf, offset)
    }

    fn sync(&self) -> io::Result<()> {
        sync_file(&self.file, self.sync)
    }

    fn sync_order(&self) -> io::Result<()> {
        sync_file(&self.file, SyncPolicy::Ordered)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
}

/// The OS clock.
#[derive(Debug)]
pub struct RealClock {
    origin: Instant,
}

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
    /// At least `d` by [`Clock::now`]: a wait that ends early (WASI under
    /// Node rounds its timeout) waits again for what is left.
    fn sleep(&self, d: Duration) {
        let until = self.now() + d;
        loop {
            let now = self.now();
            if now >= until {
                return;
            }
            std::thread::sleep(until - now);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    fn the_machine_has_memory() {
        let m = super::physical_memory().expect("the OS says");
        // More than 64 MB, less than a petabyte.
        assert!(m > 64 << 20 && m < 1 << 50, "{m}");
    }

    #[test]
    #[cfg(any(target_vendor = "apple", windows, target_os = "linux"))]
    fn the_volume_says_its_free_space() {
        let free = super::free_space(&crate::temp_dir())
            .unwrap()
            .expect("the OS says");
        // Some space, less than an exabyte.
        assert!(free > 0 && free < 1 << 60, "{free}");
    }

    /// A clone, where the volume makes one, has the file's bytes; where it
    /// cannot, nothing is left behind.
    #[test]
    // WASI: no process id, and nothing to clone with.
    #[cfg(not(target_os = "wasi"))]
    fn a_clone_has_the_bytes_or_is_not_made() {
        let dir = crate::temp_dir().join(format!("nucleus-clone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("a"), dir.join("b"));
        std::fs::write(&from, b"the bytes").unwrap();
        if super::clone_file(&from, &to).unwrap() {
            assert_eq!(std::fs::read(&to).unwrap(), b"the bytes");
        } else {
            assert!(!to.exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
