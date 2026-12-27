// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Upgrading a database in place (PLAN.md §M29 U2): raising its level to
//! the build's ([`crate::compat`]) — *finalization* — after a backup.
//!
//! [`Store::open`](crate::Store::open) finds a database below the build's
//! level and, unless [`UpgradeOptions::finalize`] holds it there:
//!
//! 1. drops the backup an earlier upgrade made (one is kept: the latest);
//! 2. backs the store's directory up — before anything is replayed or
//!    written — to [`UpgradeOptions::backup_dir`] (by default beside it,
//!    `<dir>.before-level-<to>`): each file cloned where the file system
//!    shares blocks (APFS, Btrfs, XFS: at once, and nothing used until
//!    either side is written), copied where it cannot — and then only if
//!    the volume has the room ([`FileSystem::free_space`]), or the
//!    upgrade is held, the database opened at its level, and the log and
//!    the record say why;
//! 3. raises the level, durably, before any gated format is written.
//!
//! A backup is whole when its `BACKUP-DONE` marker is there (made last);
//! one without it — an upgrade a crash cut short — is removed and made
//! again.  The store's directory keeps the record of the last upgrade
//! (`UPGRADE`, `key=value` lines): from and to which level, by which
//! release, when, the backup's path — or why it was held; a backup older
//! than [`UpgradeOptions::backup_keep`] is removed at an open.
//!
//! Going back: open the backup with the release before (it is a database
//! directory as that release left it).  After finalization the release
//! before no longer opens the database itself — the agreed rule (D33): no
//! downgrade after finalization, the backup is the way back.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nucleus_platform::beside::INSIDE;
use nucleus_platform::{FileSystem, OpenMode, Platform};

use crate::compat;

/// How a store is upgraded when it is opened below the build's level.
#[derive(Clone, Debug)]
pub struct UpgradeOptions {
    /// Raise the level at the open (the default), or hold the database
    /// at its own until an open that does — the release before then
    /// still opens it, and gated formats are not written.
    pub finalize: bool,
    /// Back up the store's directory before raising the level (the
    /// default; the owner's decision, D33).  Off: no backup — for one who
    /// keeps their own.
    pub backup: bool,
    /// Where the backup goes; `None`: beside the store's directory,
    /// `<dir>.before-level-<to>`.
    pub backup_dir: Option<PathBuf>,
    /// How long a backup is kept: removed at the first open after (and at
    /// the next upgrade, which makes its own).  30 days by default.
    pub backup_keep: Duration,
    /// Why the level is held, when not by the owner's setting — a
    /// primary whose replicas do not yet read it (§M29 U4): said in the
    /// log and the record.
    pub held_by: Option<String>,
    /// The level this build raises to; `None`: [`compat::LEVEL`].  For
    /// tests of a level not yet released.
    #[doc(hidden)]
    pub target_level: Option<u32>,
}

impl Default for UpgradeOptions {
    fn default() -> Self {
        Self {
            finalize: true,
            backup: true,
            backup_dir: None,
            backup_keep: Duration::from_secs(30 * 24 * 3600),
            held_by: None,
            target_level: None,
        }
    }
}

impl UpgradeOptions {
    /// The level this build writes a new database at and raises to.
    pub fn level(&self) -> u32 {
        self.target_level.unwrap_or(compat::LEVEL)
    }

    /// The setting `key` (one of [`KEYS`]) set to `value` — the server's
    /// `--upgrade…` flags and settings file, the embedded library's open
    /// options: `upgrade` `auto` or `hold`; `upgrade-backup` `on`, `off`
    /// or the directory; `upgrade-backup-keep` a duration (`30d`, `12h`,
    /// `90m`, `3600s`; a bare number is days).  `Ok(false)`: not one of
    /// these keys.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool, String> {
        match key {
            "upgrade" => {
                self.finalize = match value {
                    "auto" => true,
                    "hold" => false,
                    _ => return Err(format!("upgrade {value}: auto or hold")),
                }
            }
            "upgrade-backup" => match value {
                "on" => self.backup = true,
                "off" => self.backup = false,
                "" => return Err("upgrade-backup: on, off or a directory".into()),
                dir => {
                    self.backup = true;
                    self.backup_dir = Some(PathBuf::from(dir));
                }
            },
            "upgrade-backup-keep" => {
                let (n, unit) = value.split_at(
                    value
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(value.len()),
                );
                let n: u64 = n.parse().map_err(|_| {
                    format!("upgrade-backup-keep {value}: a duration (30d, 12h, 90m, 3600s)")
                })?;
                let secs = match unit {
                    "" | "d" => n.saturating_mul(24 * 3600),
                    "h" => n.saturating_mul(3600),
                    "m" => n.saturating_mul(60),
                    "s" => n,
                    _ => {
                        return Err(format!(
                            "upgrade-backup-keep {value}: a duration (30d, 12h, 90m, 3600s)"
                        ));
                    }
                };
                self.backup_keep = Duration::from_secs(secs);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// The settings [`UpgradeOptions::set`] takes.
pub const KEYS: [&str; 3] = ["upgrade", "upgrade-backup", "upgrade-backup-keep"];

/// The record of the last upgrade (the store directory's `UPGRADE`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// The level before.
    pub from: u32,
    /// The level raised to — or, held, the one it would be.
    pub to: u32,
    /// The release that made it (`compat::pack`).
    pub release: u64,
    /// When, in seconds since the Unix epoch.
    pub made: u64,
    /// The backup's directory, if one was made (and not yet removed).
    pub backup: Option<PathBuf>,
    /// When the backup was made (it is kept from then), in seconds since
    /// the Unix epoch.
    pub backup_made: u64,
    /// Why the level was not raised, if it was not.
    pub held: Option<String>,
}

/// The record's file in the store's directory.
pub const RECORD: &str = "UPGRADE";
/// The marker a whole backup carries, made last.
pub const DONE: &str = "BACKUP-DONE";

impl Record {
    /// The store directory's record, if there is one.
    pub fn read(fs: &dyn FileSystem, dir: &Path) -> std::io::Result<Option<Self>> {
        let path = dir.join(RECORD);
        if !fs.exists(&path)? {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&read_file(fs, &path)?).into_owned();
        let mut r = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            match k {
                "from" => r.from = v.parse().unwrap_or(0),
                "to" => r.to = v.parse().unwrap_or(0),
                "release" => r.release = v.parse().unwrap_or(0),
                "made" => r.made = v.parse().unwrap_or(0),
                "backup" => r.backup = Some(PathBuf::from(v)),
                "backup_made" => r.backup_made = v.parse().unwrap_or(0),
                "held" => r.held = Some(v.to_owned()),
                _ => {}
            }
        }
        Ok(Some(r))
    }

    fn write(&self, fs: &dyn FileSystem, dir: &Path) -> std::io::Result<()> {
        let mut text = format!(
            "from={}\nto={}\nrelease={}\nmade={}\n",
            self.from, self.to, self.release, self.made
        );
        if let Some(b) = &self.backup {
            text.push_str(&format!(
                "backup={}\nbackup_made={}\n",
                b.display(),
                self.backup_made
            ));
        }
        if let Some(h) = &self.held {
            text.push_str(&format!("held={}\n", h.replace('\n', " ")));
        }
        write_file(fs, &dir.join(RECORD), text.as_bytes())
    }
}

/// What an open did about the level: the new one, or why it was held.
pub(crate) enum Outcome {
    /// The level is raised to this one (after the backup, if any).
    Raised(u32),
    /// Not raised, for this reason.
    Held(String),
}

/// Drops the backup of the record when it is older than `keep` (PLAN.md
/// §M29: kept until the next upgrade or 30 days).
pub(crate) fn expire(platform: &dyn Platform, dir: &Path, keep: Duration) -> std::io::Result<()> {
    let fs = platform.fs();
    let Some(mut r) = Record::read(fs, dir)? else {
        return Ok(());
    };
    let Some(backup) = r.backup.clone() else {
        return Ok(());
    };
    if unix_secs(platform.clock().wall()).saturating_sub(r.backup_made) < keep.as_secs() {
        return Ok(());
    }
    remove_tree(fs, &backup)?;
    nucleus_platform::log!(
        "nucleus-storage: the backup made before level {} ({}) removed: kept its time",
        r.to,
        backup.display()
    );
    r.backup = None;
    r.write(fs, dir)
}

/// Backs `dir` up and says whether the level may be raised from `from`
/// to `to`.  Nothing in `dir` is changed but its record.
pub(crate) fn prepare(
    platform: &dyn Platform,
    dir: &Path,
    from: u32,
    to: u32,
    opts: &UpgradeOptions,
) -> std::io::Result<Outcome> {
    let fs = platform.fs();
    let now = unix_secs(platform.clock().wall());
    // A held open keeps the last upgrade's backup (and its time).
    let last = Record::read(fs, dir)?.unwrap_or_default();
    let mut record = Record {
        from,
        to,
        release: compat::this_release(),
        made: now,
        backup: last.backup.clone(),
        backup_made: last.backup_made,
        held: None,
    };
    if let Some(why) = &opts.held_by {
        return held(fs, dir, record, why.clone());
    }
    if !opts.finalize {
        return held(
            fs,
            dir,
            record,
            "finalization is off (upgrade = hold)".to_owned(),
        );
    }
    // The last upgrade's backup goes: one is kept — the one this upgrade
    // makes, or none if it makes none — and its room may be what this
    // one needs.
    if let Some(old) = record.backup.take() {
        remove_tree(fs, &old)?;
    }
    if opts.backup {
        let to_dir = opts
            .backup_dir
            .clone()
            .unwrap_or_else(|| beside(fs, dir, &format!("before-level-{to}")));
        if fs.exists(&to_dir)? {
            if fs.exists(&to_dir.join(DONE))? {
                return held(
                    fs,
                    dir,
                    record,
                    format!(
                        "{} holds a backup already: moved away or removed, the upgrade goes on",
                        to_dir.display()
                    ),
                );
            }
            // One a crash cut short.
            remove_tree(fs, &to_dir)?;
        }
        nucleus_platform::beside::make_room(fs, &to_dir)?;
        if let Err(why) = backup(fs, dir, &to_dir)? {
            return held(fs, dir, record, why);
        }
        record.backup = Some(to_dir);
        record.backup_made = now;
    }
    record.write(fs, dir)?;
    Ok(Outcome::Raised(to))
}

fn held(
    fs: &dyn FileSystem,
    dir: &Path,
    mut record: Record,
    why: String,
) -> std::io::Result<Outcome> {
    record.held = Some(why.clone());
    record.write(fs, dir)?;
    Ok(Outcome::Held(why))
}

/// Copies `from`'s tree to `to` (all but the lock), each file cloned
/// where the volume can; `Ok(Err(why))` when the room is short.
fn backup(fs: &dyn FileSystem, from: &Path, to: &Path) -> std::io::Result<Result<(), String>> {
    let files = files(fs, from, Path::new(""))?;
    fs.create_dir_all(to)?;
    let mut cloned = false;
    let mut first = true;
    for rel in &files {
        if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs.create_dir_all(&to.join(parent))?;
        }
        if first {
            first = false;
            cloned = fs.clone_file(&from.join(rel), &to.join(rel))?;
            if cloned {
                continue;
            }
            // Copies: is there the room?
            let need = files
                .iter()
                .map(|f| size(fs, &from.join(f)))
                .sum::<std::io::Result<u64>>()?;
            if let Some(free) = fs.free_space(to)? {
                // A margin for the database to go on growing.
                let margin = (need / 10).max(64 << 20);
                if free < need.saturating_add(margin) {
                    remove_tree(fs, to)?;
                    return Ok(Err(format!(
                        "the backup needs {} MiB, and {} MiB more to go on; the volume of {} \
                         has {} MiB free (make room, set where the backup goes, or turn it off)",
                        need >> 20,
                        margin >> 20,
                        to.display(),
                        free >> 20
                    )));
                }
            }
        } else if cloned && fs.clone_file(&from.join(rel), &to.join(rel))? {
            continue;
        }
        copy(fs, &from.join(rel), &to.join(rel))?;
    }
    for d in dirs(&files) {
        fs.sync_dir(&to.join(d))?;
    }
    write_file(fs, &to.join(DONE), b"")?;
    fs.sync_dir(to)?;
    Ok(Ok(()))
}

/// The directories `files` are in (relative, the root as ""), each once.
fn dirs(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut d: Vec<PathBuf> = files
        .iter()
        .map(|f| f.parent().map(Path::to_path_buf).unwrap_or_default())
        .collect();
    d.push(PathBuf::new());
    d.sort();
    d.dedup();
    d
}

/// The files under `dir` (relative paths), all but the lock, and what is
/// not the database's own (its keys, a backup of it).
fn files(fs: &dyn FileSystem, dir: &Path, rel: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for name in fs.list_dir(&dir.join(rel))? {
        let r = rel.join(&name);
        if rel.as_os_str().is_empty() && (name == "LOCK" || name == RECORD || name == INSIDE) {
            continue;
        }
        match fs.list_dir(&dir.join(&r)) {
            Ok(_) => out.extend(files(fs, dir, &r)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => out.push(r),
            // (Any other failure to list it is the error, as in
            // `remove_tree`.)
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Removes the tree at `path`, if there is one.
pub(crate) fn remove_tree(fs: &dyn FileSystem, path: &Path) -> std::io::Result<()> {
    if !fs.exists(path)? {
        return Ok(());
    }
    match fs.list_dir(path) {
        Ok(names) => {
            for n in names {
                remove_tree(fs, &path.join(n))?;
            }
            fs.remove_dir(path)
        }
        // Not a directory: a file, removed.
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => fs.remove_file(path),
        // Any other failure to list it is the error — not taken for a
        // file, the rest of the tree removed past it (found by builds of
        // other levels through crashes, PLAN.md §M29 U6: an I/O error in
        // the listing came back later as "not empty", or not at all).
        Err(e) => Err(e),
    }
}

fn size(fs: &dyn FileSystem, path: &Path) -> std::io::Result<u64> {
    fs.open(path, OpenMode::ReadOnly)?.size()
}

fn copy(fs: &dyn FileSystem, from: &Path, to: &Path) -> std::io::Result<()> {
    let src = fs.open(from, OpenMode::ReadOnly)?;
    let dst = fs.open(to, OpenMode::CreateNew)?;
    let len = src.size()?;
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    while at < len {
        let n = usize::try_from((len - at).min(buf.len() as u64)).unwrap_or(buf.len());
        src.read_exact_at(&mut buf[..n], at)?;
        dst.write_all_at(&buf[..n], at)?;
        at += n as u64;
    }
    dst.sync()
}

fn read_file(fs: &dyn FileSystem, path: &Path) -> std::io::Result<Vec<u8>> {
    let f = fs.open(path, OpenMode::ReadOnly)?;
    let mut buf = vec![0u8; usize::try_from(f.size()?).unwrap_or(0)];
    f.read_exact_at(&mut buf, 0)?;
    Ok(buf)
}

/// Writes `path` whole and durably: to a temporary file, renamed over it.
fn write_file(fs: &dyn FileSystem, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    if fs.exists(&tmp)? {
        fs.remove_file(&tmp)?;
    }
    let f = fs.open(&tmp, OpenMode::CreateNew)?;
    f.write_all_at(bytes, 0)?;
    f.sync()?;
    drop(f);
    fs.rename(&tmp, path)?;
    fs.sync_dir(path.parent().unwrap_or(Path::new("")))
}

/// `dir`'s sibling named `<dir's name>.<suffix>`, or that name within it
/// where it can have none ([`nucleus_platform::beside`]).
fn beside(fs: &dyn FileSystem, dir: &Path, suffix: &str) -> PathBuf {
    if let Some(stem) = nucleus_platform::beside::inside(fs, dir) {
        let mut p = stem.into_os_string();
        p.push(format!(".{suffix}"));
        return p.into();
    }
    let name = dir
        .file_name()
        .map_or_else(|| "database".into(), |n| n.to_string_lossy().into_owned());
    dir.with_file_name(format!("{name}.{suffix}"))
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What `nucleus upgrade status` shows of the database in `dir`.
#[derive(Clone, Debug)]
pub struct Status {
    /// Its level and releases, from the data file's header.
    pub versions: compat::Versions,
    /// The level this build writes.
    pub build: u32,
    /// The last upgrade's record.
    pub record: Option<Record>,
}

impl Status {
    /// Reads them without opening the database (nothing written).
    pub fn read(fs: &dyn FileSystem, dir: &Path) -> crate::Result<Self> {
        let meta = crate::peek_meta(fs, &dir.join("data"))?;
        Ok(Self {
            versions: compat::Versions::read(|i| meta[i]),
            build: compat::LEVEL,
            record: Record::read(fs, dir)?,
        })
    }

    /// What an open by this build with `opts` would do: `Ok` with what,
    /// or `Err` with why it would not open or would hold the level.
    pub fn plan(
        &self,
        fs: &dyn FileSystem,
        dir: &Path,
        opts: &UpgradeOptions,
    ) -> Result<String, String> {
        let (have, build) = (self.versions.level, opts.level());
        match opts.target_level {
            Some(to) => self.versions.check_up_to(to),
            None => self.versions.check(),
        }
        .map_err(|e| e.to_string())?;
        // (Above it: a server's with several databases.)
        if have >= build {
            return Ok(format!(
                "at level {have}, which this build reads and writes: nothing to upgrade"
            ));
        }
        if let Some(why) = &opts.held_by {
            return Err(format!(
                "at level {have}, this build writes {build}: held — {why}"
            ));
        }
        if !opts.finalize {
            return Err(format!(
                "at level {have}, this build writes {build}: held (upgrade = hold) — \
                 the release before still opens it"
            ));
        }
        if !opts.backup {
            return Ok(format!(
                "at level {have}: upgraded to {build} as it opens, with no backup (upgrade-backup = off)"
            ));
        }
        let to = opts
            .backup_dir
            .clone()
            .unwrap_or_else(|| beside(fs, dir, &format!("before-level-{build}")));
        let need = files(fs, dir, Path::new(""))
            .and_then(|f| {
                f.iter()
                    .map(|f| size(fs, &dir.join(f)))
                    .sum::<std::io::Result<u64>>()
            })
            .map_err(|e| e.to_string())?;
        let at = to
            .parent()
            .filter(|p| fs.exists(p).unwrap_or(false))
            .unwrap_or(dir);
        let free = fs.free_space(at).map_err(|e| e.to_string())?;
        let margin = (need / 10).max(64 << 20);
        match free {
            Some(free) if free < need.saturating_add(margin) => Err(format!(
                "at level {have}, this build writes {build}: the backup to {} needs up to {} MiB \
                 (less where the volume clones files), {} MiB free — the upgrade would be held",
                to.display(),
                need >> 20,
                free >> 20
            )),
            _ => Ok(format!(
                "at level {have}: backed up to {} (up to {} MiB; cloned where the volume can), \
                 then upgraded to {build} as it opens",
                to.display(),
                need >> 20
            )),
        }
    }
}

/// Removes the last upgrade's backup now (`nucleus upgrade forget-backup`);
/// the path it was at, if there was one.
pub fn forget_backup(fs: &dyn FileSystem, dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let Some(mut r) = Record::read(fs, dir)? else {
        return Ok(None);
    };
    let Some(b) = r.backup.take() else {
        return Ok(None);
    };
    remove_tree(fs, &b)?;
    r.write(fs, dir)?;
    Ok(Some(b))
}
