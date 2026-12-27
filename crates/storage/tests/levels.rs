// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A database's level (PLAN.md §M29 U1): a new one at this build's, a
//! file from before levels read as level 1 and given it, the release
//! that last opened it kept, and a level a newer release raised refused —
//! before anything is replayed — naming that release.

use std::path::Path;
use std::sync::Arc;

use nucleus_platform::Platform;
use nucleus_platform::sim::SimPlatform;
use nucleus_storage::compat::{self, LEVEL, META_LEVEL, META_OPENED_BY, META_RAISED_BY, READS};
use nucleus_storage::{Batch, Error, Pager, Store, StoreOptions};

const DIR: &str = "/db";

fn open(p: &Arc<SimPlatform>) -> Result<Store, Error> {
    Store::open(
        Arc::clone(p) as Arc<dyn Platform>,
        Path::new(DIR),
        &StoreOptions::default(),
    )
    .map(|(s, _)| s)
}

/// Sets meta slots of the closed database's header, as another build would.
fn set(p: &SimPlatform, slots: &[(usize, u64)]) {
    let pager = Pager::open(p.fs(), &Path::new(DIR).join("data")).unwrap();
    for &(i, v) in slots {
        pager.set_meta(i, v).unwrap();
    }
    pager.sync().unwrap();
    pager.close().unwrap();
}

fn written(store: &Store) {
    let b = Batch {
        meta: 1,
        ops: vec![(b"k".to_vec(), Some(b"v".to_vec()))],
    };
    store.write(&b).unwrap();
    store.checkpoint().unwrap();
}

#[test]
fn a_new_database_is_at_this_builds_level() {
    let p = Arc::new(SimPlatform::new(1));
    let store = open(&p).unwrap();
    written(&store);
    let v = store.versions();
    assert_eq!(v.level, LEVEL);
    assert_eq!(v.raised_by, compat::this_release());
    assert_eq!(v.opened_by, compat::this_release());
    store.close().unwrap();
    let store = open(&p).unwrap();
    assert_eq!(store.versions(), v);
}

#[test]
fn a_file_from_before_levels_is_level_1_and_says_who_opened_it() {
    let p = Arc::new(SimPlatform::new(2));
    let store = open(&p).unwrap();
    written(&store);
    store.close().unwrap();
    set(
        &p,
        &[(META_LEVEL, 0), (META_RAISED_BY, 0), (META_OPENED_BY, 0)],
    );
    let store = open(&p).unwrap();
    written(&store);
    let v = store.versions();
    assert_eq!((v.level, v.raised_by), (1, 0));
    assert_eq!(v.opened_by, compat::this_release());
    store.close().unwrap();
    let raw = Pager::open(p.fs(), &Path::new(DIR).join("data")).unwrap();
    assert_eq!(raw.meta(META_LEVEL), 1, "the level written down");
}

#[test]
fn a_level_a_newer_release_raised_is_refused_naming_it() {
    let p = Arc::new(SimPlatform::new(3));
    let store = open(&p).unwrap();
    written(&store);
    store.close().unwrap();
    let newer = compat::pack(7, 3, 1);
    set(
        &p,
        &[(META_LEVEL, u64::from(READS) + 1), (META_RAISED_BY, newer)],
    );
    let e = open(&p).unwrap_err();
    assert!(matches!(e, Error::Newer(_)), "{e:?}");
    let msg = e.to_string();
    assert!(
        msg.contains("7.3.1") && msg.contains(&format!("level {}", READS + 1)),
        "{msg}"
    );
    // Refused before anything was written: the header as the newer
    // release left it.
    let raw = Pager::open(p.fs(), &Path::new(DIR).join("data")).unwrap();
    assert_eq!(raw.meta(META_LEVEL), u64::from(READS) + 1);
    assert_eq!(raw.meta(META_RAISED_BY), newer);
}
