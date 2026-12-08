// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! An LSM tree's compactions drop the versions no snapshot sees (PLAN.md
//! §M14.28 L4d), as commits drop them from the B+tree leaves they
//! rewrite: a key written over and over keeps a few versions, not all —
//! and a snapshot held keeps the version it reads.  Commits drop them from
//! the memtable too (§M14.28 L5), before any save.

use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::Platform;
use nucleus_platform::sim::SimPlatform;
use nucleus_txn::{Engine, EngineKind, EngineOptions};

/// The store's entries of user key `k…` (its versions).
fn stored(e: &Engine, prefix: &[u8]) -> usize {
    e.store()
        .read()
        .unwrap()
        .range(Bound::Included(prefix), Bound::Unbounded)
        .unwrap()
        .map(Result::unwrap)
        .take_while(|(k, _)| k.starts_with(prefix))
        .count()
}

fn write(e: &Engine, k: &[u8], v: &[u8]) {
    let mut t = e.begin();
    t.put(k, v).unwrap();
    t.commit().unwrap();
}

#[test]
fn compactions_drop_versions_no_snapshot_sees() {
    let p: Arc<dyn Platform> = Arc::new(SimPlatform::new(1));
    let e = Engine::open(p, Path::new("/db"), EngineOptions::default()).unwrap();
    let t = e.begin();
    assert!(t.add_engine(b"k", b"l", EngineKind::Lsm).unwrap());
    t.commit().unwrap();
    let mut old = None;
    for i in 1..=40u32 {
        write(&e, b"k1", format!("v{i}").as_bytes());
        write(&e, b"k2", b"steady");
        if i == 10 {
            old = Some(e.begin());
        }
        if i % 2 == 0 {
            e.checkpoint().unwrap();
            e.store().compact(&mut || true).unwrap();
        }
    }
    e.checkpoint().unwrap();
    e.store().compact(&mut || true).unwrap();
    let old = old.unwrap();
    assert_eq!(old.get(b"k1").unwrap().as_deref(), Some(&b"v10"[..]));
    assert_eq!(e.begin().get(b"k1").unwrap().as_deref(), Some(&b"v40"[..]));
    // v10 (what the snapshot reads) and the 30 after it stay; of the 9
    // before, what merges reached went.
    let held = stored(&e, b"k1");
    assert!(
        (31..40).contains(&held),
        "{held} versions of k1 stored with a snapshot held"
    );
    drop(old);
    for i in 41..=48u32 {
        write(&e, b"k1", format!("v{i}").as_bytes());
        e.checkpoint().unwrap();
        e.store().compact(&mut || true).unwrap();
    }
    assert_eq!(e.begin().get(b"k1").unwrap().as_deref(), Some(&b"v48"[..]));
    assert_eq!(
        e.begin().get(b"k2").unwrap().as_deref(),
        Some(&b"steady"[..])
    );
    let left = stored(&e, b"k1");
    assert!(left < held, "{left} versions of k1 left (held {held})");
    assert!(left <= 3, "{left} versions of k1 left");
}

/// A key deleted while its older versions lie in older runs: merges above
/// the last level keep its tombstone, so no snapshot reads an older
/// version as live (dropping it there fails this), and drop what is under
/// it in the runs they merge.
#[test]
fn a_deleted_key_stays_deleted_through_merges() {
    let p: Arc<dyn Platform> = Arc::new(SimPlatform::new(2));
    let e = Engine::open(p, Path::new("/db"), EngineOptions::default()).unwrap();
    let t = e.begin();
    assert!(t.add_engine(b"k", b"l", EngineKind::Lsm).unwrap());
    t.commit().unwrap();
    // A large last level, so the merges after stay above it.
    let mut t = e.begin();
    for i in 0..400u32 {
        t.put(format!("k5-{i:04}").as_bytes(), &[7; 1000]).unwrap();
    }
    t.commit().unwrap();
    e.checkpoint().unwrap();
    e.store().compact(&mut || true).unwrap();
    // k3's versions in runs of their own, merged into a tier above it.
    for i in 1..=4u32 {
        write(&e, b"k3", format!("v{i}").as_bytes());
        e.checkpoint().unwrap();
    }
    e.store().compact(&mut || true).unwrap();
    let mut t = e.begin();
    t.delete(b"k3").unwrap();
    t.commit().unwrap();
    for i in 0..60u32 {
        write(
            &e,
            format!("k4-{}", i % 7).as_bytes(),
            format!("{i}").as_bytes(),
        );
        e.checkpoint().unwrap();
        e.store().compact(&mut || true).unwrap();
        assert_eq!(e.begin().get(b"k3").unwrap(), None, "after round {i}");
    }
    // Left: the tombstone and the one version under it in a run it was
    // not merged with — both go when a merge reaches the last level.
    assert!(
        stored(&e, b"k3") <= 2,
        "{} entries of k3 left",
        stored(&e, b"k3")
    );
}

/// Commits drop from the memtable what no snapshot sees, as from the
/// B+tree's leaves: a key written over and over between saves keeps a few
/// versions in memory, not all (a read steps over each one kept) — a
/// snapshot held keeps the version it reads, and a key deleted over older
/// versions in a run stays deleted.
#[test]
fn commits_drop_versions_in_memory() {
    let p: Arc<dyn Platform> = Arc::new(SimPlatform::new(3));
    let e = Engine::open(p, Path::new("/db"), EngineOptions::default()).unwrap();
    let t = e.begin();
    assert!(t.add_engine(b"k", b"l", EngineKind::Lsm).unwrap());
    t.commit().unwrap();
    // k3's first versions in a run; the rest, and its deletion, in memory.
    write(&e, b"k3", b"saved");
    e.checkpoint().unwrap();
    let mut old = None;
    for i in 1..=200u32 {
        write(&e, b"k1", format!("v{i}").as_bytes());
        if i == 50 {
            old = Some(e.begin());
        }
        if i == 100 {
            let mut t = e.begin();
            t.delete(b"k3").unwrap();
            t.commit().unwrap();
        } else if i < 100 {
            write(&e, b"k3", format!("v{i}").as_bytes());
        }
    }
    let old = old.unwrap();
    assert_eq!(old.get(b"k1").unwrap().as_deref(), Some(&b"v50"[..]));
    assert_eq!(old.get(b"k3").unwrap().as_deref(), Some(&b"v49"[..]));
    assert_eq!(e.begin().get(b"k1").unwrap().as_deref(), Some(&b"v200"[..]));
    assert_eq!(e.begin().get(b"k3").unwrap(), None);
    let held = stored(&e, b"k1");
    assert!(
        (151..=152).contains(&held),
        "{held} versions of k1 in memory with a snapshot held"
    );
    drop(old);
    for i in 201..=205u32 {
        write(&e, b"k1", format!("v{i}").as_bytes());
        write(&e, b"k3x", b"other");
    }
    assert_eq!(e.begin().get(b"k1").unwrap().as_deref(), Some(&b"v205"[..]));
    assert_eq!(e.begin().get(b"k3").unwrap(), None);
    assert!(
        stored(&e, b"k1") <= 2,
        "{} versions of k1",
        stored(&e, b"k1")
    );
    // Saved, merged, reopened: the same.
    e.checkpoint().unwrap();
    e.store().compact(&mut || true).unwrap();
    assert_eq!(e.begin().get(b"k3").unwrap(), None);
    assert_eq!(e.begin().get(b"k1").unwrap().as_deref(), Some(&b"v205"[..]));
}

/// The same where each commit writes many of the memtable's keys — their
/// garbage found by one walk over the memtable (issue #12), not a look
/// for each: every key keeps a few versions, a snapshot held keeps what
/// it reads, deleted keys stay deleted.
#[test]
fn commits_of_many_keys_drop_versions_in_memory() {
    let p: Arc<dyn Platform> = Arc::new(SimPlatform::new(4));
    let e = Engine::open(p, Path::new("/db"), EngineOptions::default()).unwrap();
    let t = e.begin();
    assert!(t.add_engine(b"k", b"l", EngineKind::Lsm).unwrap());
    t.commit().unwrap();
    let key = |j: u32| format!("k{j:03}").into_bytes();
    let mut old = None;
    for i in 1..=40u32 {
        let mut t = e.begin();
        for j in 0..300u32 {
            if i == 30 && j % 3 == 0 {
                t.delete(&key(j)).unwrap();
            } else if i < 30 || j % 3 != 0 {
                t.put(&key(j), format!("v{i}").as_bytes()).unwrap();
            }
        }
        t.commit().unwrap();
        if i == 9 {
            // No snapshot yet: a few versions a key (found by the walk).
            for j in [0u32, 1, 299] {
                let n = stored(&e, &key(j));
                assert!(n <= 2, "{n} versions of k{j:03} after {i} commits");
            }
        }
        if i == 10 {
            old = Some(e.begin());
        }
    }
    let old = old.unwrap();
    for j in [0u32, 1, 150, 299] {
        assert_eq!(old.get(&key(j)).unwrap().as_deref(), Some(&b"v10"[..]));
    }
    // Held by the snapshot: v10 and what came after it.  (The memtable
    // now large beside a commit's keys, each key is looked at alone.)
    let held = stored(&e, &key(1));
    assert!(
        (31..=32).contains(&held),
        "{held} versions with a snapshot held"
    );
    drop(old);
    let mut t = e.begin();
    for j in 0..300u32 {
        if j % 3 != 0 {
            t.put(&key(j), b"last").unwrap();
        }
    }
    t.commit().unwrap();
    let r = e.begin();
    for j in 0..300u32 {
        let want = (j % 3 != 0).then_some(&b"last"[..]);
        assert_eq!(r.get(&key(j)).unwrap().as_deref(), want, "k{j:03}");
        if j % 3 != 0 {
            assert!(
                stored(&e, &key(j)) <= 2,
                "{} versions of k{j:03}",
                stored(&e, &key(j))
            );
        }
    }
}
