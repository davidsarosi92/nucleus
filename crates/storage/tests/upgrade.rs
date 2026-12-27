// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Upgrading a database in place (PLAN.md §M29 U2): below the build's
//! level, a store is backed up and raised at the open — or held, and
//! why recorded; the backup opens as the database it was; it is kept
//! until the next upgrade or its time.  A level not yet released stands
//! in for the build's ([`UpgradeOptions::target_level`]).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nucleus_platform::Platform;
use nucleus_platform::sim::SimPlatform;
use nucleus_storage::upgrade::{DONE, Record, UpgradeOptions};
use nucleus_storage::{Batch, Error, Store, StoreOptions};

const DIR: &str = "/db";

fn opts(level: u32, f: impl FnOnce(&mut UpgradeOptions)) -> StoreOptions {
    let mut o = StoreOptions::default();
    o.upgrade.target_level = Some(level);
    f(&mut o.upgrade);
    o
}

fn open_at(p: &Arc<SimPlatform>, dir: &str, o: &StoreOptions) -> Result<Store, Error> {
    Store::open(Arc::clone(p) as Arc<dyn Platform>, Path::new(dir), o).map(|(s, _)| s)
}

fn put(store: &Store, k: &[u8]) {
    let b = Batch {
        meta: 1,
        ops: vec![(k.to_vec(), Some(b"v".to_vec()))],
    };
    store.write(&b).unwrap();
}

/// A database at level 1 with `k1` checkpointed and `k2` only in the WAL.
fn level_1(seed: u64) -> Arc<SimPlatform> {
    let p = Arc::new(SimPlatform::new(seed));
    let s = open_at(&p, DIR, &opts(1, |_| {})).unwrap();
    put(&s, b"k1");
    s.checkpoint().unwrap();
    put(&s, b"k2");
    s.close().unwrap();
    p
}

fn record(p: &SimPlatform) -> Record {
    Record::read(p.fs(), Path::new(DIR))
        .unwrap()
        .expect("a record")
}

#[test]
fn backed_up_then_raised_and_the_backup_is_the_database_it_was() {
    let p = level_1(1);
    let s = open_at(&p, DIR, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 2);
    assert!(s.get(b"k1").unwrap().is_some() && s.get(b"k2").unwrap().is_some());
    put(&s, b"k3");
    s.close().unwrap();
    let r = record(&p);
    assert_eq!((r.from, r.to, r.held.as_deref()), (1, 2, None));
    let backup = r.backup.expect("a backup");
    assert_eq!(backup, Path::new("/db.before-level-2"));
    assert!(p.fs().exists(&backup.join(DONE)).unwrap());
    // The release before opens the backup: level 1, k1 and k2 (the WAL
    // came with it), not k3.
    let b = open_at(&p, "/db.before-level-2", &opts(1, |_| {})).unwrap();
    assert_eq!(b.versions().level, 1);
    assert!(b.get(b"k1").unwrap().is_some() && b.get(b"k2").unwrap().is_some());
    assert!(b.get(b"k3").unwrap().is_none());
    b.close().unwrap();
    // The release before refuses the upgraded one, naming the level.
    let e = open_at(&p, DIR, &opts(1, |_| {})).unwrap_err();
    assert!(matches!(e, Error::Newer(_)), "{e}");
}

#[test]
fn held_when_finalization_is_off() {
    let p = level_1(2);
    let s = open_at(&p, DIR, &opts(2, |u| u.finalize = false)).unwrap();
    assert_eq!(s.versions().level, 1);
    put(&s, b"k3");
    s.close().unwrap();
    let r = record(&p);
    assert!(r.held.is_some() && r.backup.is_none());
    assert!(!p.fs().exists(Path::new("/db.before-level-2")).unwrap());
    // The release before still opens it; a later open that finalizes
    // raises it.
    open_at(&p, DIR, &opts(1, |_| {})).unwrap().close().unwrap();
    let s = open_at(&p, DIR, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
    assert!(record(&p).held.is_none());
}

/// Held for a reason not the owner's (a primary whose replicas read
/// less, §M29 U4): said in the record, and the level kept.
#[test]
fn held_for_a_reason_given() {
    let p = level_1(9);
    let s = open_at(
        &p,
        DIR,
        &opts(2, |u| u.held_by = Some("replica r1 reads level 1".into())),
    )
    .unwrap();
    assert_eq!(s.versions().level, 1);
    s.close().unwrap();
    assert_eq!(record(&p).held.as_deref(), Some("replica r1 reads level 1"));
    assert!(!p.fs().exists(Path::new("/db.before-level-2")).unwrap());
}

#[test]
fn no_backup_when_turned_off_and_one_where_asked() {
    let p = level_1(3);
    let s = open_at(&p, DIR, &opts(2, |u| u.backup = false)).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
    assert!(record(&p).backup.is_none());
    assert!(!p.fs().exists(Path::new("/db.before-level-2")).unwrap());

    let s = open_at(
        &p,
        DIR,
        &opts(3, |u| u.backup_dir = Some("/elsewhere/b".into())),
    )
    .unwrap();
    assert_eq!(s.versions().level, 3);
    s.close().unwrap();
    assert_eq!(
        record(&p).backup.as_deref(),
        Some(Path::new("/elsewhere/b"))
    );
    assert!(p.fs().exists(Path::new("/elsewhere/b/data")).unwrap());
}

#[test]
fn held_when_the_room_is_short_and_nothing_left_behind() {
    let p = level_1(4);
    p.sim_fs().set_free_space(Some(1 << 20));
    let s = open_at(&p, DIR, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 1, "not raised without its backup");
    assert!(s.get(b"k2").unwrap().is_some(), "and open as it was");
    s.close().unwrap();
    let r = record(&p);
    assert!(
        r.held.as_deref().is_some_and(|h| h.contains("MiB")),
        "{r:?}"
    );
    assert!(!p.fs().exists(Path::new("/db.before-level-2")).unwrap());
    // With the room: raised.
    p.sim_fs().set_free_space(Some(1 << 40));
    let s = open_at(&p, DIR, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
}

#[test]
fn a_backup_a_crash_cut_short_is_made_again() {
    let p = level_1(5);
    let fs = p.fs();
    fs.create_dir_all(Path::new("/db.before-level-2")).unwrap();
    let f = fs
        .open(
            Path::new("/db.before-level-2/data"),
            nucleus_platform::OpenMode::CreateNew,
        )
        .unwrap();
    f.write_all_at(b"half", 0).unwrap();
    drop(f);
    let s = open_at(&p, DIR, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
    let b = open_at(&p, "/db.before-level-2", &opts(1, |_| {})).unwrap();
    assert!(b.get(b"k2").unwrap().is_some());
    b.close().unwrap();
}

#[test]
fn the_backup_is_kept_until_its_time_or_the_next_upgrade() {
    let p = level_1(6);
    open_at(&p, DIR, &opts(2, |_| {})).unwrap().close().unwrap();
    let first = Path::new("/db.before-level-2");
    // The next upgrade makes its own and drops the last.
    open_at(&p, DIR, &opts(3, |_| {})).unwrap().close().unwrap();
    assert!(!p.fs().exists(first).unwrap());
    let second = Path::new("/db.before-level-3");
    assert!(p.fs().exists(&second.join(DONE)).unwrap());
    // Kept 29 days, gone after 31.
    p.sim_clock().advance(Duration::from_secs(29 * 24 * 3600));
    open_at(&p, DIR, &opts(3, |_| {})).unwrap().close().unwrap();
    assert!(p.fs().exists(second).unwrap());
    p.sim_clock().advance(Duration::from_secs(2 * 24 * 3600));
    open_at(&p, DIR, &opts(3, |_| {})).unwrap().close().unwrap();
    assert!(!p.fs().exists(second).unwrap());
    assert!(record(&p).backup.is_none());
}

/// On a real disk: cloned where the volume can (APFS here, Btrfs or XFS),
/// copied elsewhere — either way the backup opens as it was.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI: no process id")]
fn on_a_real_disk_the_backup_opens() {
    let root = nucleus_platform::temp_dir().join(format!("nucleus-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p: Arc<dyn Platform> = Arc::new(nucleus_platform::real::RealPlatform::new().unwrap());
    let dir = root.join("db");
    let (s, _) = Store::open(Arc::clone(&p), &dir, &opts(1, |_| {})).unwrap();
    for i in 0..2000u32 {
        put(&s, &i.to_be_bytes());
    }
    s.checkpoint().unwrap();
    s.close().unwrap();
    let (s, _) = Store::open(Arc::clone(&p), &dir, &opts(2, |_| {})).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
    let (b, _) = Store::open(
        Arc::clone(&p),
        &root.join("db.before-level-2"),
        &opts(1, |_| {}),
    )
    .unwrap();
    assert_eq!(b.versions().level, 1);
    assert!(b.get(&1999u32.to_be_bytes()).unwrap().is_some());
    b.close().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// A directory with nothing beside it to write in (a container's volume):
/// the backup within it, and no backup in the backup.
#[cfg(unix)]
#[test]
fn the_backup_within_where_nothing_goes_beside() {
    use std::os::unix::fs::PermissionsExt;
    let root = nucleus_platform::temp_dir().join(format!("nucleus-within-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("db");
    std::fs::create_dir_all(&dir).unwrap();
    let mode = |m| std::fs::set_permissions(&root, PermissionsExt::from_mode(m)).unwrap();
    mode(0o555);
    if std::fs::write(root.join("x"), "").is_ok() {
        // Root writes anywhere.
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let p: Arc<dyn Platform> = Arc::new(nucleus_platform::real::RealPlatform::new().unwrap());
    let open = |d: &std::path::Path, level| Store::open(Arc::clone(&p), d, &opts(level, |_| {}));
    let (s, _) = open(&dir, 1).unwrap();
    put(&s, b"k");
    s.close().unwrap();
    std::fs::create_dir_all(dir.join("beside")).unwrap();
    std::fs::write(dir.join("beside/db.keyring"), "keys").unwrap();
    let (s, _) = open(&dir, 2).unwrap();
    assert_eq!(s.versions().level, 2);
    s.close().unwrap();
    let kept = dir.join("beside/db.before-level-2");
    assert!(!kept.join("beside").exists());
    let (b, _) = open(&kept, 1).unwrap();
    assert!(b.get(b"k").unwrap().is_some());
    b.close().unwrap();
    // The next one's, and the one before it gone.
    let (s, _) = open(&dir, 3).unwrap();
    s.close().unwrap();
    assert!(!kept.exists() && dir.join("beside/db.before-level-3").exists());
    assert_eq!(
        std::fs::read(dir.join("beside/db.keyring")).unwrap(),
        b"keys"
    );
    mode(0o755);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_held_open_keeps_the_last_backup_and_its_time() {
    let p = level_1(7);
    open_at(&p, DIR, &opts(2, |_| {})).unwrap().close().unwrap();
    let made = record(&p).backup_made;
    p.sim_clock().advance(Duration::from_secs(3600));
    open_at(&p, DIR, &opts(3, |u| u.finalize = false))
        .unwrap()
        .close()
        .unwrap();
    let r = record(&p);
    assert!(r.held.is_some());
    assert_eq!(r.backup.as_deref(), Some(Path::new("/db.before-level-2")));
    assert_eq!(r.backup_made, made);
    assert!(p.fs().exists(Path::new("/db.before-level-2")).unwrap());
}

#[test]
fn status_plan_and_forgetting_the_backup() {
    use nucleus_storage::upgrade::{Status, forget_backup};
    let p = level_1(8);
    let st = Status::read(p.fs(), Path::new(DIR)).unwrap();
    assert_eq!(st.versions.level, 1);
    assert!(st.record.is_none());
    let plan = |o: &StoreOptions| st.plan(p.fs(), Path::new(DIR), &o.upgrade);
    assert!(
        plan(&opts(1, |_| {}))
            .unwrap()
            .contains("nothing to upgrade")
    );
    assert!(
        plan(&opts(2, |_| {}))
            .unwrap()
            .contains("/db.before-level-2")
    );
    assert!(
        plan(&opts(2, |u| u.finalize = false))
            .unwrap_err()
            .contains("held")
    );
    p.sim_fs().set_free_space(Some(1 << 20));
    assert!(plan(&opts(2, |_| {})).unwrap_err().contains("MiB free"));
    p.sim_fs().set_free_space(None);
    open_at(&p, DIR, &opts(2, |_| {})).unwrap().close().unwrap();
    let st = Status::read(p.fs(), Path::new(DIR)).unwrap();
    assert_eq!(st.versions.level, 2);
    // A newer level than this build's: the plan says it would not open.
    assert!(
        st.plan(p.fs(), Path::new(DIR), &opts(1, |_| {}).upgrade)
            .is_err()
    );
    assert_eq!(
        forget_backup(p.fs(), Path::new(DIR)).unwrap().as_deref(),
        Some(Path::new("/db.before-level-2"))
    );
    assert!(!p.fs().exists(Path::new("/db.before-level-2")).unwrap());
    assert!(record(&p).backup.is_none());
}
