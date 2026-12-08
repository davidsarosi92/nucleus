// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Branches of a database of versioned keys (PLAN.md §M14.13 B2): an
//! engine per branch, its clock starting where its parent's was; commits
//! on each side invisible to the other; what transactions running at the
//! branch point wrote — spilled intents, unlogged fresh ranges — not in
//! the branch.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::Platform;
use nucleus_platform::sim::SimPlatform;
use nucleus_storage::StoreOptions;
use nucleus_txn::{Engine, EngineOptions, Error, MAIN_NAME};

fn opts() -> EngineOptions {
    EngineOptions {
        store: StoreOptions {
            cache_pages: 64,
            wal_segment_size: 1 << 16,
            ..Default::default()
        },
        checkpoint_wal_bytes: 1 << 20,
        history: 0,
        history_time: 0,
        txn_memory: 4096, // so a large transaction spills intents
        wal_minimal: true,
        replication: false,
    }
}

fn open(p: &Arc<SimPlatform>) -> Engine {
    Engine::open(Arc::clone(p) as Arc<dyn Platform>, Path::new("/db"), opts()).unwrap()
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn all(e: &Engine) -> Model {
    e.begin()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn put(e: &Engine, k: &str, v: &str) {
    let mut t = e.begin();
    t.put(k.as_bytes(), v.as_bytes()).unwrap();
    t.commit().unwrap();
}

fn model(pairs: &[(&str, &str)]) -> Model {
    pairs
        .iter()
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect()
}

#[test]
fn a_branch_starts_from_its_parents_commits_and_goes_its_own_way() {
    let p = Arc::new(SimPlatform::new(1));
    let main = open(&p);
    put(&main, "a", "1");
    put(&main, "b", "1");
    let at = main.visible();
    let dev = main.create_branch("dev").unwrap();
    assert_eq!(dev.visible(), at);
    assert_eq!(dev.branch_info().name, "dev");
    assert_eq!(all(&dev), model(&[("a", "1"), ("b", "1")]));

    put(&main, "a", "main");
    put(&dev, "a", "dev");
    put(&dev, "c", "dev");
    assert_eq!(all(&main), model(&[("a", "main"), ("b", "1")]));
    assert_eq!(all(&dev), model(&[("a", "dev"), ("b", "1"), ("c", "dev")]));
    // Each clock goes on from the branch point on its own.
    assert!(main.visible() > at && dev.visible() > at);

    // One engine per branch, whoever asks.
    let again = main.branch("dev").unwrap();
    put(&again, "d", "dev");
    assert_eq!(all(&dev).len(), 4);
    let names: Vec<_> = main.branches().into_iter().map(|b| b.name).collect();
    assert_eq!(names, [MAIN_NAME, "dev"]);

    // Reopened: both, from their own logs.
    let (m, d) = (all(&main), all(&dev));
    drop((main, dev, again));
    p.sim_fs().crash();
    let main = open(&p);
    let dev = main.branch("dev").unwrap();
    assert_eq!(all(&main), m);
    assert_eq!(all(&dev), d);
    assert_eq!(dev.branch(MAIN_NAME).unwrap().visible(), main.visible());
    main.store().check_pages().unwrap();
}

#[test]
fn transactions_running_at_the_branch_point_are_not_in_the_branch() {
    let p = Arc::new(SimPlatform::new(2));
    let main = open(&p);
    put(&main, "k", "before");
    // A transaction large enough to spill intents into the store, and one
    // writing a fresh range without the WAL — both running.
    let mut big = main.begin();
    for i in 0..400 {
        big.put(format!("big{i:04}").as_bytes(), &[7; 64]).unwrap();
    }
    let mut fresh = main.begin();
    fresh.fresh(b"f", b"g");
    for i in 0..400 {
        fresh.put(format!("f{i:04}").as_bytes(), &[8; 64]).unwrap();
    }
    assert!(main.intent_count().unwrap() > 0);

    let dev = main.create_branch("dev").unwrap();
    assert_eq!(all(&dev), model(&[("k", "before")]));
    // The spilled intents are there, as after a crash: no one's, and
    // vacuum deletes them.
    assert!(dev.intent_count().unwrap() > 0);
    dev.vacuum().unwrap();
    assert_eq!(dev.intent_count().unwrap(), 0);
    assert!(main.intent_count().unwrap() > 0);
    // The branch writes the same keys freely.
    let mut t = dev.begin();
    t.put(b"big0000", b"dev").unwrap();
    t.put(b"f0000", b"dev").unwrap();
    t.commit().unwrap();

    big.commit().unwrap();
    fresh.commit().unwrap();
    assert_eq!(all(&main).len(), 801);
    assert_eq!(
        all(&dev),
        model(&[("big0000", "dev"), ("f0000", "dev"), ("k", "before")])
    );
    main.vacuum().unwrap();
    dev.vacuum().unwrap();
    main.store().check_pages().unwrap();
}

#[test]
fn dropped_and_reset_branches() {
    let p = Arc::new(SimPlatform::new(3));
    let main = open(&p);
    put(&main, "a", "1");
    let dev = main.create_branch("dev").unwrap();
    put(&dev, "x", "1");
    let t = dev.begin();
    main.drop_branch("dev").unwrap();
    assert!(t.get(b"a").is_err());
    let mut w = dev.begin();
    assert!(
        w.put(b"y", b"1")
            .and_then(|_| w.commit().map(|_| ()))
            .is_err()
    );
    assert!(matches!(main.branch("dev"), Err(Error::Storage(_))));

    let dev = main.create_branch("dev").unwrap();
    put(&dev, "x", "2");
    put(&main, "a", "2");
    let dev2 = main.reset_branch("dev").unwrap();
    assert_eq!(all(&dev2), model(&[("a", "2")]));
    assert!(dev.begin().get(b"x").is_err());
    put(&dev2, "z", "3");
    assert_eq!(
        all(&main.branch("dev").unwrap()),
        model(&[("a", "2"), ("z", "3")])
    );
    main.store().check_pages().unwrap();
}

fn open_with_history(p: &Arc<SimPlatform>, history: u64) -> Engine {
    Engine::open(
        Arc::clone(p) as Arc<dyn Platform>,
        Path::new("/db"),
        EngineOptions { history, ..opts() },
    )
    .unwrap()
}

/// A branch at a past snapshot (B4): the parent as it was then — later
/// versions, deletes and spilled transactions taken out —, the parent
/// unchanged.
#[test]
fn a_branch_at_a_past_snapshot() {
    let p = Arc::new(SimPlatform::new(4));
    let main = open_with_history(&p, 1000);
    put(&main, "a", "1");
    put(&main, "b", "1");
    let at = main.visible();
    put(&main, "a", "2");
    let mut t = main.begin();
    t.delete(b"b").unwrap();
    t.commit().unwrap();
    put(&main, "c", "3");
    // A transaction after it, large enough to spill: intents and a status.
    let mut big = main.begin();
    for i in 0..400 {
        big.put(format!("big{i:04}").as_bytes(), &[7; 64]).unwrap();
    }
    big.commit().unwrap();
    assert!(main.intent_count().unwrap() > 0);
    let now = all(&main);

    let past = main.create_branch_at("past", at).unwrap();
    assert_eq!(all(&past), model(&[("a", "1"), ("b", "1")]));
    assert_eq!(past.intent_count().unwrap(), 0);
    assert_eq!(all(&main), now);
    // Its own way from there; its clock past the parent's.
    put(&past, "a", "past");
    assert!(past.visible() > main.visible());
    assert_eq!(all(&past), model(&[("a", "past"), ("b", "1")]));
    drop((main, past));
    p.sim_fs().crash();
    let main = open_with_history(&p, 1000);
    assert_eq!(all(&main), now);
    assert_eq!(
        all(&main.branch("past").unwrap()),
        model(&[("a", "past"), ("b", "1")])
    );
    main.store().check_pages().unwrap();
}

#[test]
fn a_snapshot_not_kept_cannot_be_branched() {
    let p = Arc::new(SimPlatform::new(5));
    let main = open(&p); // no history
    put(&main, "a", "1");
    let at = main.visible();
    put(&main, "a", "2");
    main.vacuum().unwrap();
    assert!(matches!(
        main.create_branch_at("past", at),
        Err(Error::SnapshotTooOld)
    ));
    assert_eq!(main.branches().len(), 1);
}

/// A crash after the branch is made, before it is rolled back: the next
/// start rolls it back, as its tag says.
#[test]
fn rolling_back_is_finished_after_a_crash() {
    let p = Arc::new(SimPlatform::new(6));
    let main = open_with_history(&p, 1000);
    put(&main, "a", "1");
    let at = main.visible();
    put(&main, "a", "2");
    put(&main, "b", "2");
    // Made, tagged, not rolled back (what the engine does first).
    let tag = at.to_string().parse::<u64>().unwrap() + 1;
    main.store().create_branch_tagged("past", tag).unwrap();
    drop(main);
    p.sim_fs().crash();
    let main = open_with_history(&p, 1000);
    let past = main.branch("past").unwrap();
    assert_eq!(all(&past), model(&[("a", "1")]));
    assert_eq!(past.store().tag(), 0);
    assert_eq!(all(&main), model(&[("a", "2"), ("b", "2")]));
}

/// An empty branch at a clock of its own (PLAN.md §M17.5): what a replica
/// seeds a branch of its primary's into — nothing of its parent's in it,
/// its commits at the timestamps given from that clock on, across a
/// crash; and a replica's role is every branch's.
#[test]
fn an_empty_branch_at_a_clock_of_its_own() {
    let p = Arc::new(SimPlatform::new(7));
    let main = open(&p);
    for i in 0..10 {
        put(&main, &format!("k{i}"), "main");
    }
    let main_last = main.last_commit();
    let b = main
        .create_empty_branch("seeded", nucleus_txn::Timestamp::from(3))
        .unwrap();
    assert_eq!(all(&b), Model::new());
    assert_eq!(u64::from(b.last_commit()), 3);
    // A primary's commits at its timestamps, below the parent's.
    let mut t = b.begin_replicated();
    t.put(b"s", b"1").unwrap();
    t.commit_replicated(nucleus_txn::Timestamp::from(5), None)
        .unwrap();
    assert_eq!(all(&b), model(&[("s", "1")]));
    assert_eq!(main.last_commit(), main_last);
    // The role is the database's.
    main.set_replica(true);
    assert!(b.is_replica());
    let mut t = b.begin();
    assert!(matches!(t.put(b"x", b"1"), Err(Error::ReadOnly)));
    drop(t);
    main.set_replica(false);
    assert!(!b.is_replica());
    // Across a crash, and the checkpoint after.
    drop(b);
    drop(main);
    p.sim_fs().crash();
    let main = open(&p);
    let b = main.branch("seeded").unwrap();
    assert_eq!(all(&b), model(&[("s", "1")]));
    assert_eq!(u64::from(b.last_commit()), 5);
    put(&b, "t", "2");
    assert_eq!(u64::from(b.last_commit()), 6);
    main.checkpoint().unwrap();
    drop(b);
    drop(main);
    let main = open(&p);
    let b = main.branch("seeded").unwrap();
    assert_eq!(all(&b), model(&[("s", "1"), ("t", "2")]));
    assert_eq!(all(&main).len(), 10);
    // Dropped like any other.
    drop(b);
    main.drop_branch("seeded").unwrap();
    assert!(main.branch("seeded").is_err());
}

/// A branch's engine started again in the same process, every handle
/// of the one before dropped: its clock where its last commit left it,
/// its commits seen.
#[test]
fn a_branch_engine_started_again_keeps_its_clock() {
    let p = Arc::new(SimPlatform::new(8));
    let main = open(&p);
    put(&main, "a", "1");
    let b = main.create_branch("dev").unwrap();
    put(&b, "b", "2");
    put(&b, "c", "3");
    let last = b.last_commit();
    drop(b);
    let b = main.branch("dev").unwrap();
    assert_eq!(b.last_commit(), last);
    assert_eq!(all(&b), model(&[("a", "1"), ("b", "2"), ("c", "3")]));
}
