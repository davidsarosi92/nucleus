// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Where a database keeps what is not in its directory but goes with it:
//! its keys, the backup before an upgrade (PLAN.md §M30 B4).
//!
//! That is beside the directory, `<dir>.keyring`: a copy of the directory
//! alone does not carry its keys.  But a directory that is a volume of its
//! own (a container's `/data`) has nothing beside it that lasts, and may
//! have a neighbourhood nobody may write in: then it is within,
//! `<dir>/beside/<name of dir>.keyring`.

use std::path::{Path, PathBuf};

use crate::FileSystem;

/// The directory within a database's for what goes beside others'.
pub const INSIDE: &str = "beside";

/// What there may be of a database's keys.
const KEYS: [&str; 4] = ["keyring", "root-key", "secrets-key", "subject-keys"];

fn with(stem: &Path, end: &str) -> PathBuf {
    let mut s = stem.as_os_str().to_owned();
    s.push(".");
    s.push(end);
    PathBuf::from(s)
}

/// The names' beginning within `dir`.
fn stem(dir: &Path) -> PathBuf {
    let name = dir.file_name().unwrap_or("database".as_ref());
    dir.join(INSIDE).join(name)
}

/// The beginning of the names within `dir`, if what goes with the database
/// there belongs within; `None`: beside it.
pub fn inside(fs: &dyn FileSystem, dir: &Path) -> Option<PathBuf> {
    let there = |p: &Path| fs.exists(p).unwrap_or(false);
    (there(dir) && (there(&dir.join(INSIDE)) || fs.kept_apart(dir))).then(|| stem(dir))
}

/// [`inside`], of its keys: those there are stay where they are.
pub fn keys_inside(fs: &dyn FileSystem, dir: &Path) -> Option<PathBuf> {
    let any = |stem: &Path| {
        KEYS.iter()
            .any(|k| fs.exists(&with(stem, k)).unwrap_or(false))
    };
    let within = stem(dir);
    if any(&within) {
        return Some(within);
    }
    // (`/data/` as `/data`.)
    let out = dir.components().collect::<PathBuf>();
    if any(&out) {
        return None;
    }
    inside(fs, dir)
}

/// Makes the directory `path` goes into, where that is one within a
/// database's.
pub fn make_room(fs: &dyn FileSystem, path: &Path) -> std::io::Result<()> {
    let Some(d) = path.parent().filter(|d| d.ends_with(INSIDE)) else {
        return Ok(());
    };
    if !fs.exists(d)? {
        fs.create_dir_all(d)?;
        if let Some(database) = d.parent() {
            fs.sync_dir(database)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::real::RealFs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn beside_or_within() {
        let base = std::env::temp_dir().join(format!("nucleus-beside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d = base.join("db");
        let fs = RealFs::new(Default::default());
        assert_eq!(keys_inside(&fs, &d), None, "not there yet");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(keys_inside(&fs, &d), None);
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 1, "nothing left");

        let mode = |m| std::fs::set_permissions(&base, PermissionsExt::from_mode(m)).unwrap();
        mode(0o555);
        // (Root writes anywhere.)
        if std::fs::write(base.join("x"), "").is_err() {
            let within = d.join("beside").join("db");
            assert_eq!(keys_inside(&fs, &d), Some(within.clone()));
            assert_eq!(inside(&fs, &d), Some(within.clone()));
            assert_eq!(inside(&fs, &d.join("")), Some(within.clone()));
            // Keys beside it stay: made when it could be written there.
            mode(0o755);
            std::fs::write(base.join("db.keyring"), "").unwrap();
            mode(0o555);
            assert_eq!(keys_inside(&fs, &d), None);
            assert_eq!(keys_inside(&fs, &d.join("")), None);
            assert_eq!(inside(&fs, &d), Some(within.clone()), "a backup");
            // Once within, there: whoever may write beside it.
            make_room(&fs, &with(&within, "keyring")).unwrap();
            mode(0o755);
            assert_eq!(keys_inside(&fs, &d), None);
            std::fs::remove_file(base.join("db.keyring")).unwrap();
            assert_eq!(keys_inside(&fs, &d), Some(within.clone()));
            std::fs::write(with(&within, "root-key"), "").unwrap();
            std::fs::write(base.join("db.root-key"), "").unwrap();
            assert_eq!(keys_inside(&fs, &d), Some(within));
        }
        mode(0o755);
        std::fs::remove_dir_all(&base).unwrap();
        // The root of all has nothing beside it.
        assert!(fs.kept_apart(Path::new("/")));
    }
}
