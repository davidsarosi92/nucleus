// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! MVCC tests: snapshot isolation's guarantees (and its documented write
//! skew), garbage collection, recovery, concurrency, crashes.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nucleus_platform::harness;
use nucleus_platform::sim::{CrashMode, Faults, SimPlatform};
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::StoreOptions;
use nucleus_txn::{Engine, EngineOptions, Error, Timestamp, TxnOptions};

fn opts() -> EngineOptions {
    EngineOptions {
        store: StoreOptions {
            cache_pages: 32,
            wal_segment_size: 4096,
            ..Default::default()
        },
        checkpoint_wal_bytes: 16 << 10,
        history: 0,
        history_time: 0,
        txn_memory: 64 << 20,
        wal_minimal: true,
        replication: false,
    }
}

fn engine_on(p: &Arc<SimPlatform>, opts: EngineOptions) -> Result<Engine, Error> {
    Engine::open(Arc::clone(p) as Arc<dyn Platform>, Path::new("/db"), opts)
}

fn engine() -> (Arc<SimPlatform>, Engine) {
    let p = Arc::new(SimPlatform::new(1));
    let e = engine_on(&p, opts()).unwrap();
    (p, e)
}

fn put(e: &Engine, k: &str, v: &str) -> Timestamp {
    let mut t = e.begin();
    t.put(k.as_bytes(), v.as_bytes()).unwrap();
    t.commit().unwrap()
}

fn get(t: &nucleus_txn::Transaction, k: &str) -> Option<String> {
    t.get(k.as_bytes())
        .unwrap()
        .map(|v| String::from_utf8(v).unwrap())
}

fn scan_all(t: &nucleus_txn::Transaction) -> Vec<(String, String)> {
    t.scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|r| {
            let (k, v) = r.unwrap();
            (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap())
        })
        .collect()
}

#[test]
fn reads_its_own_writes_and_rolls_back() {
    let (_p, e) = engine();
    put(&e, "a", "1");
    let mut t = e.begin();
    t.put(b"b", b"2").unwrap();
    t.delete(b"a").unwrap();
    assert_eq!(get(&t, "a"), None);
    assert_eq!(get(&t, "b").as_deref(), Some("2"));
    assert_eq!(scan_all(&t), vec![("b".into(), "2".into())]);
    t.rollback();
    let t = e.begin();
    assert_eq!(scan_all(&t), vec![("a".into(), "1".into())]);
}

#[test]
fn a_snapshot_does_not_move() {
    let (_p, e) = engine();
    put(&e, "a", "1");
    let reader = e.begin();
    put(&e, "a", "2");
    put(&e, "b", "new");
    let mut t = e.begin();
    t.delete(b"a").unwrap();
    t.commit().unwrap();
    // No dirty reads, no non-repeatable reads, no phantoms.
    assert_eq!(get(&reader, "a").as_deref(), Some("1"));
    assert_eq!(get(&reader, "b"), None);
    assert_eq!(scan_all(&reader), vec![("a".into(), "1".into())]);
    assert_eq!(scan_all(&e.begin()), vec![("b".into(), "new".into())]);
}

#[test]
fn uncommitted_writes_are_invisible() {
    let (_p, e) = engine();
    let mut writer = e.begin();
    writer.put(b"a", b"dirty").unwrap();
    let reader = e.begin();
    assert_eq!(get(&reader, "a"), None);
    writer.commit().unwrap();
    assert_eq!(get(&reader, "a"), None); // its snapshot predates the commit
    assert_eq!(get(&e.begin(), "a").as_deref(), Some("dirty"));
}

#[test]
fn first_committer_wins() {
    let (_p, e) = engine();
    put(&e, "x", "0");
    let mut t1 = e.begin();
    let mut t2 = e.begin();
    t1.put(b"x", b"t1").unwrap();
    t2.put(b"x", b"t2").unwrap();
    t1.commit().unwrap();
    let err = t2.commit().unwrap_err();
    assert!(matches!(err, Error::Conflict { ref key } if key == b"x") && err.is_retryable());
    assert_eq!(get(&e.begin(), "x").as_deref(), Some("t1"));
}

#[test]
fn a_large_commit_conflicts_as_a_small_one_does() {
    // A commit of many keys is kept as the run of its keys, a small one's
    // keys one by one: writers and readers that began before either
    // conflict with them alike — at the write, at the commit, and when
    // they validate a read of a key or a range.
    let (_p, e) = engine();
    let key = |i: u32| format!("k{i:05}").into_bytes();
    let serializable = || {
        e.begin_with(TxnOptions {
            isolation: nucleus_txn::Isolation::Serializable,
            ..TxnOptions::default()
        })
        .unwrap()
    };
    for (lo, n) in [(0u32, 5u32), (1000, 3000)] {
        let early = e.begin();
        let mut late = e.begin();
        late.put(&key(lo + 2), b"late").unwrap(); // before the commit
        let reads_key = serializable();
        reads_key.get(&key(lo + 3)).unwrap();
        let reads_range = serializable();
        let _ = reads_range
            .scan(
                Bound::Included(&key(lo + 1)[..]),
                Bound::Excluded(&key(lo + 4)[..]),
            )
            .unwrap()
            .count();
        let reads_other = serializable();
        reads_other.get(&key(lo + n + 10)).unwrap();

        let mut t = e.begin();
        for i in lo..lo + n {
            t.put(&key(i), b"v").unwrap();
        }
        t.commit().unwrap();

        let mut early = early;
        assert!(
            matches!(early.put(&key(lo + 1), b"x"), Err(Error::Conflict { .. })),
            "{n} keys: at the write"
        );
        early.put(&key(lo + n + 1), b"x").unwrap(); // not written: no conflict
        early.commit().unwrap();
        assert!(
            matches!(late.commit(), Err(Error::Conflict { .. })),
            "{n} keys: at the commit"
        );
        for (mut t, what) in [(reads_key, "a key read"), (reads_range, "a range read")] {
            t.put(b"elsewhere", b"x").unwrap();
            assert!(
                matches!(t.commit(), Err(Error::Conflict { .. })),
                "{n} keys: {what}"
            );
        }
        let mut t = reads_other;
        t.put(b"elsewhere", b"y").unwrap();
        t.commit().unwrap();
    }
}

#[test]
fn write_skew_is_possible_under_snapshot_isolation() {
    // Two doctors on call; each goes off call if the other is still on.
    // Under snapshot isolation both succeed (documented; §M14 fixes it).
    let (_p, e) = engine();
    put(&e, "alice", "on");
    put(&e, "bob", "on");
    let mut t1 = e.begin();
    let mut t2 = e.begin();
    if get(&t1, "bob").as_deref() == Some("on") {
        t1.put(b"alice", b"off").unwrap();
    }
    if get(&t2, "alice").as_deref() == Some("on") {
        t2.put(b"bob", b"off").unwrap();
    }
    t1.commit().unwrap();
    t2.commit().unwrap();
    let t = e.begin();
    assert_eq!(
        (get(&t, "alice").as_deref(), get(&t, "bob").as_deref()),
        (Some("off"), Some("off"))
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn lost_updates_cannot_happen() {
    let (_p, e) = engine();
    put(&e, "counter", "0");
    let threads = 6;
    let per = 25;
    std::thread::scope(|s| {
        for _ in 0..threads {
            let e = e.clone();
            s.spawn(move || {
                for _ in 0..per {
                    loop {
                        let mut t = e.begin();
                        let n: u64 = get(&t, "counter").unwrap().parse().unwrap();
                        // A conflict can surface at the write or the commit.
                        let r = t
                            .put(b"counter", (n + 1).to_string().as_bytes())
                            .and_then(|()| t.commit());
                        match r {
                            Ok(_) => break,
                            Err(err) if err.is_retryable() => continue,
                            Err(err) => panic!("{err}"),
                        }
                    }
                }
            });
        }
    });
    assert_eq!(
        get(&e.begin(), "counter"),
        Some((threads * per).to_string())
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_retry_after_settling_sees_the_commit_it_lost_to() {
    let (p, e) = engine();
    put(&e, "k", "0");
    let mut loser = e.begin();
    // A slow disk: the winner's commit is applied, then waits for its log.
    p.sim_fs().set_sync_delay(Duration::from_secs(2));
    std::thread::scope(|s| {
        let winner = s.spawn(|| put(&e, "k", "1"));
        while p.sim_fs().syncs_waiting() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        p.sim_fs().set_sync_delay(Duration::ZERO);
        // (At the write or at the commit.)
        let lost = loser
            .put(b"k", b"2")
            .and_then(|()| loser.commit().map(|_| ()));
        assert!(lost.unwrap_err().is_retryable());
        // Retried at once, the loser would begin before the winner's commit
        // (not visible until durable) and lose again.
        assert_eq!(get(&e.begin(), "k").as_deref(), Some("0"));
        e.settle().unwrap();
        let mut retry = e.begin();
        assert_eq!(get(&retry, "k").as_deref(), Some("1"));
        retry.put(b"k", b"2").unwrap();
        retry.commit().unwrap();
        winner.join().unwrap();
    });
    assert_eq!(get(&e.begin(), "k").as_deref(), Some("2"));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn transfers_keep_the_total() {
    let (_p, e) = engine();
    let accounts = 8u64;
    let mut t = e.begin();
    for a in 0..accounts {
        t.put(format!("acct{a}").as_bytes(), b"100").unwrap();
    }
    t.commit().unwrap();
    let total = |t: &nucleus_txn::Transaction| -> u64 {
        scan_all(t)
            .iter()
            .map(|(_, v)| v.parse::<u64>().unwrap())
            .sum()
    };
    std::thread::scope(|s| {
        for id in 0..4u64 {
            let e = e.clone();
            s.spawn(move || {
                let rng = SplitMix64::new(id);
                for _ in 0..40 {
                    loop {
                        let mut t = e.begin();
                        let (from, to) = (rng.below(accounts), rng.below(accounts));
                        let (fk, tk) = (format!("acct{from}"), format!("acct{to}"));
                        let f: u64 = get(&t, &fk).unwrap().parse().unwrap();
                        let amount = rng.below(f + 1);
                        // A conflict can surface at a write or the commit.
                        let r = t
                            .put(fk.as_bytes(), (f - amount).to_string().as_bytes())
                            .and_then(|()| {
                                let g: u64 = get(&t, &tk).unwrap().parse().unwrap();
                                t.put(tk.as_bytes(), (g + amount).to_string().as_bytes())
                            })
                            .and_then(|()| t.commit().map(|_| ()));
                        match r {
                            Ok(()) => break,
                            Err(err) if err.is_retryable() => continue,
                            Err(err) => panic!("{err}"),
                        }
                    }
                }
            });
        }
        let e = e.clone();
        s.spawn(move || {
            for _ in 0..100 {
                assert_eq!(
                    total(&e.begin()),
                    accounts * 100,
                    "a snapshot saw money appear or vanish"
                );
            }
        });
    });
    assert_eq!(total(&e.begin()), accounts * 100);
}

#[test]
fn old_versions_are_collected() {
    let (_p, e) = engine();
    for i in 0..20 {
        put(&e, "k", &i.to_string());
    }
    // Each commit collected all but the version its own snapshot read: two
    // left, and vacuum takes the older one.
    assert_eq!(e.version_count().unwrap(), 2);
    assert_eq!(e.vacuum().unwrap(), 1);
    assert_eq!(e.version_count().unwrap(), 1);

    let old = e.begin();
    for i in 20..30 {
        put(&e, "k", &i.to_string());
    }
    // The open snapshot pins the version it sees, and everything newer.
    assert_eq!(get(&old, "k").as_deref(), Some("19"));
    assert_eq!(e.version_count().unwrap(), 11);
    drop(old);
    put(&e, "k", "last");
    assert_eq!(e.version_count().unwrap(), 2);

    // Deleted keys leave a tombstone until vacuum sweeps it.
    let mut t = e.begin();
    t.delete(b"k").unwrap();
    t.commit().unwrap();
    assert_eq!(e.vacuum().unwrap(), 2); // the tombstone and the value under it
    assert_eq!(e.version_count().unwrap(), 0);
}

/// Keys of group `g` (its first five bytes, a table's prefix).
fn grouped(g: u8, i: u32) -> Vec<u8> {
    let mut k = vec![1, 0, 0, 0, g];
    k.extend_from_slice(&i.to_be_bytes());
    k
}

fn delete_all(e: &Engine, g: u8, ids: std::ops::Range<u32>) {
    let mut t = e.begin();
    for i in ids {
        t.delete(&grouped(g, i)).unwrap();
    }
    t.commit().unwrap();
}

#[test]
fn deleted_rows_are_swept_by_their_group_once_enough_were() {
    // A table emptied (or dropped), another left: the first's tombstones
    // and the values under them go once a thousand were committed there,
    // the second's group untouched.
    let (_p, e) = engine();
    let mut t = e.begin();
    for i in 0..3000 {
        t.put(&grouped(1, i), b"row").unwrap();
        t.put(&grouped(2, i), b"row").unwrap();
    }
    t.commit().unwrap();
    delete_all(&e, 1, 0..999);
    delete_all(&e, 2, 0..10);
    assert!(!e.garbage_due(), "999 deletes: not yet");
    assert_eq!(e.vacuum_garbage(&mut || true).unwrap(), 0);
    delete_all(&e, 1, 999..3000);
    assert!(e.garbage_due());
    // (A commit's leaves lose what no snapshot sees: the second batch's
    // took a few of the first's.)
    let removed = e.vacuum_garbage(&mut || true).unwrap();
    assert!((5900..=6000).contains(&removed), "{removed}");
    assert!(!e.garbage_due());
    // Group 1 empty; group 2's 2 990 rows and its ten tombstones (with the
    // values under them) waiting for its thousand, or a vacuum.
    let left = e.version_count().unwrap();
    assert!((2990..=3010).contains(&left), "{left}");
    e.vacuum().unwrap();
    assert_eq!(e.version_count().unwrap(), 2990);
}

#[test]
fn a_group_swept_waits_for_a_fifth_of_what_it_kept() {
    // PostgreSQL's autovacuum thresholds: 1 000 deletes, and a fifth of
    // the entries the last sweep left besides.
    let (_p, e) = engine();
    let mut t = e.begin();
    for i in 0..21_000 {
        t.put(&grouped(1, i), b"row").unwrap();
    }
    t.commit().unwrap();
    delete_all(&e, 1, 0..1000);
    assert!(e.garbage_due());
    assert_eq!(e.vacuum_garbage(&mut || true).unwrap(), 2000);
    // 20 000 left: due again at 1 000 + 4 000.
    delete_all(&e, 1, 1000..5999);
    assert!(!e.garbage_due());
    delete_all(&e, 1, 5999..6000);
    assert!(e.garbage_due());
}

#[test]
fn a_snapshot_keeps_the_deleted_rows_a_garbage_sweep_would_take() {
    let (_p, e) = engine();
    let mut t = e.begin();
    for i in 0..1500 {
        t.put(&grouped(1, i), b"row").unwrap();
    }
    t.commit().unwrap();
    let old = e.begin();
    delete_all(&e, 1, 0..1500);
    // Held by the snapshot: not due (a sweep would leave them all).
    assert!(!e.garbage_due());
    assert_eq!(e.vacuum_garbage(&mut || true).unwrap(), 0);
    assert_eq!(
        old.get(&grouped(1, 7)).unwrap().as_deref(),
        Some(&b"row"[..])
    );
    // Once it ends, the next sweep takes them.
    drop(old);
    assert!(e.garbage_due());
    assert_eq!(e.vacuum_garbage(&mut || true).unwrap(), 3000);
    assert_eq!(e.version_count().unwrap(), 0);
}

#[test]
fn a_garbage_sweep_stopped_goes_on_the_next_time() {
    let (_p, e) = engine();
    let mut t = e.begin();
    for i in 0..40_000 {
        t.put(&grouped(1, i), b"row").unwrap();
    }
    t.commit().unwrap();
    delete_all(&e, 1, 0..40_000);
    let removed = e.vacuum_garbage(&mut || false).unwrap();
    assert!(removed > 0 && removed < 80_000, "{removed}");
    assert!(e.garbage_due(), "stopped: still due");
    e.vacuum_garbage(&mut || true).unwrap();
    assert_eq!(e.version_count().unwrap(), 0);
    assert!(!e.garbage_due());
}

#[test]
fn a_range_vacuum_takes_only_its_range() {
    // A queue: keys put, then deleted; their tombstones stay until a
    // vacuum — of the queue's range alone, here.
    let (_p, e) = engine();
    for i in 0..10 {
        put(&e, &format!("q{i}"), "row");
        put(&e, &format!("z{i}"), "row");
    }
    let old = e.begin();
    let mut t = e.begin();
    for i in 0..10 {
        t.delete(format!("q{i}").as_bytes()).unwrap();
        t.delete(format!("z{i}").as_bytes()).unwrap();
    }
    t.commit().unwrap();
    // A snapshot from before the deletes keeps them.
    assert_eq!(e.vacuum_range(b"q", b"r").unwrap(), 0);
    assert_eq!(get(&old, "q3").as_deref(), Some("row"));
    drop(old);
    // Each deleted key's tombstone and the value under it; `z` untouched.
    assert_eq!(e.vacuum_range(b"q", b"r").unwrap(), 20);
    assert_eq!(e.version_count().unwrap(), 20);
    assert_eq!(scan_all(&e.begin()), Vec::<(String, String)>::new());
    assert_eq!(e.vacuum().unwrap(), 20);
    assert_eq!(e.version_count().unwrap(), 0);
}

#[test]
fn commits_collect_only_what_no_snapshot_sees() {
    // Keys over many leaves, written in batches of all sizes (hot keys
    // among them), snapshots of every age open meanwhile: each reads what
    // it read when it began, through the commits' collection — and a crash
    // (replay brings back what the collection dropped) changes none of it.
    harness::run(
        "txn_commits_collect_only_what_no_snapshot_sees",
        4,
        |seed| {
            type Model = BTreeMap<Vec<u8>, Vec<u8>>;
            let p = Arc::new(SimPlatform::new(seed));
            let mut e = engine_on(&p, opts()).unwrap();
            let rng = SplitMix64::new(seed);
            let mut model = Model::new();
            let mut snaps: Vec<(nucleus_txn::Transaction, Model)> = Vec::new();
            let read = |t: &nucleus_txn::Transaction| -> Model {
                t.scan(Bound::Unbounded, Bound::Unbounded)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            for round in 0..60 {
                let mut t = e.begin();
                let n = match rng.below(3) {
                    0 => 1 + rng.below(4),
                    1 => 20 + rng.below(60),
                    _ => 150 + rng.below(250),
                };
                for _ in 0..n {
                    let k = if rng.below(3) == 0 {
                        format!("hot{}", rng.below(6))
                    } else {
                        format!("key{:04}", rng.below(600))
                    }
                    .into_bytes();
                    if rng.below(4) == 0 {
                        t.delete(&k).unwrap();
                        model.remove(&k);
                    } else {
                        let v = vec![round as u8; 40 + rng.below(160) as usize];
                        t.put(&k, &v).unwrap();
                        model.insert(k, v);
                    }
                }
                t.commit().unwrap();
                if rng.below(3) == 0 {
                    snaps.push((e.begin(), model.clone()));
                }
                if !snaps.is_empty() && rng.below(3) == 0 {
                    snaps.remove(rng.below(snaps.len() as u64) as usize);
                }
                for (t, m) in &snaps {
                    assert_eq!(&read(t), m, "round {round}: a snapshot moved");
                }
                if round == 30 {
                    snaps.clear();
                    drop(e);
                    p.sim_fs().crash();
                    e = engine_on(&p, opts()).unwrap();
                    assert_eq!(read(&e.begin()), model, "after the crash");
                }
            }
            snaps.clear();
            // With no snapshot open, a commit rewriting every leaf leaves about
            // a version a key: its own, the one under it, and a tombstone a
            // leaf ends with here and there.
            let mut t = e.begin();
            for k in model.keys() {
                t.put(k, b"last").unwrap();
            }
            t.commit().unwrap();
            let live = model.len() as u64;
            let versions = e.version_count().unwrap();
            assert!(
                versions <= 2 * live + live / 4,
                "{versions} versions of {live} keys"
            );
            e.vacuum().unwrap();
            assert_eq!(e.version_count().unwrap(), live);
            assert_eq!(read(&e.begin()).len() as u64, live);
        },
    );
}

#[test]
fn history_keeps_old_snapshots_readable() {
    let p = Arc::new(SimPlatform::new(1));
    let e = engine_on(
        &p,
        EngineOptions {
            history: 100,
            history_time: 0,
            ..opts()
        },
    )
    .unwrap();
    let t1 = put(&e, "k", "v1");
    put(&e, "k", "v2");
    e.vacuum().unwrap();
    let old = e
        .begin_with(TxnOptions {
            at: Some(t1),
            ..TxnOptions::default()
        })
        .unwrap();
    assert_eq!(get(&old, "k").as_deref(), Some("v1"));
    let mut old = old;
    assert!(matches!(old.put(b"x", b"y"), Err(Error::ReadOnly)));

    let (_p, e) = engine(); // no history
    let t1 = put(&e, "k", "v1");
    put(&e, "k", "v2");
    put(&e, "k", "v3");
    assert!(matches!(
        e.begin_with(TxnOptions {
            at: Some(t1),
            ..TxnOptions::default()
        }),
        Err(Error::SnapshotTooOld)
    ));
}

#[test]
fn keys_with_zero_bytes_and_prefixes() {
    let (_p, e) = engine();
    let keys: Vec<&[u8]> = vec![
        b"",
        b"\x00",
        b"\x00\x00",
        b"\x00\xff",
        b"a",
        b"a\x00",
        b"ab",
    ];
    let mut t = e.begin();
    for k in &keys {
        t.put(k, k).unwrap();
    }
    t.commit().unwrap();
    let t = e.begin();
    let got: Vec<Vec<u8>> = t
        .scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    let mut want: Vec<Vec<u8>> = keys.iter().map(|k| k.to_vec()).collect();
    want.sort();
    assert_eq!(got, want);
    let got: Vec<Vec<u8>> = t
        .scan(Bound::Included(b"a"), Bound::Excluded(b"ab"))
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    assert_eq!(got, vec![b"a".to_vec(), b"a\x00".to_vec()]);
    for k in &keys {
        assert_eq!(t.get(k).unwrap().as_deref(), Some(*k));
    }
}

#[test]
fn scans_match_a_model() {
    harness::run("txn_scans_match_a_model", 8, |seed| {
        let p = Arc::new(SimPlatform::new(seed));
        let e = engine_on(&p, opts()).unwrap();
        let rng = SplitMix64::new(seed);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let key = |rng: &SplitMix64| format!("{:03}", rng.below(300)).into_bytes();
        for _ in 0..30 {
            let mut t = e.begin();
            let mut local = model.clone();
            for _ in 0..20 {
                let k = key(&rng);
                if rng.below(3) == 0 {
                    t.delete(&k).unwrap();
                    local.remove(&k);
                } else {
                    let v = rng.next_u64().to_le_bytes().to_vec();
                    t.put(&k, &v).unwrap();
                    local.insert(k, v);
                }
            }
            // Mid-transaction scans merge its writes with the snapshot.
            let (a, b) = (key(&rng), key(&rng));
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let got: Vec<_> = t
                .scan(Bound::Included(&lo), Bound::Excluded(&hi))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let want: Vec<_> = local
                .range(lo.clone()..hi.clone())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(got, want);
            if rng.below(4) == 0 {
                t.rollback();
            } else {
                t.commit().unwrap();
                model = local;
            }
        }
        let got: Vec<_> = e
            .begin()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(got, model.into_iter().collect::<Vec<_>>());
    });
}

#[test]
fn recovery_keeps_commits_and_timestamps() {
    let (p, e) = engine();
    put(&e, "a", "1");
    let ts = put(&e, "b", "2");
    drop(e);
    p.sim_fs().crash();
    let e = engine_on(&p, opts()).unwrap();
    assert_eq!(e.visible(), ts);
    let t = e.begin();
    assert_eq!(
        scan_all(&t),
        vec![("a".into(), "1".into()), ("b".into(), "2".into())]
    );
    assert!(put(&e, "c", "3") > ts);
}

/// Recovery drops what the commits it replays dropped (gh #40): a crash
/// after many overwrites of a few keys, with no checkpoint since, leaves
/// a key's versions as commits left them — not every one the log since
/// wrote — while what the history keeps still reads, and redo gathering
/// little or much.
#[test]
fn recovery_drops_what_commits_dropped() {
    for history in [0u64, 7] {
        for redo_bytes in [0usize, 4096, nucleus_storage::store::REDO_BYTES] {
            let opts = || EngineOptions {
                history,
                checkpoint_wal_bytes: u64::MAX,
                store: StoreOptions {
                    redo_bytes,
                    ..opts().store
                },
                ..opts()
            };
            let p = Arc::new(SimPlatform::new(history + redo_bytes as u64));
            let e = engine_on(&p, opts()).unwrap();
            let rng = SplitMix64::new(9);
            let mut model: BTreeMap<String, String> = BTreeMap::new();
            let mut states = Vec::new();
            for i in 0..600 {
                let k = format!("k{}", rng.below(12));
                let ts = if rng.below(9) == 0 {
                    let mut t = e.begin();
                    t.delete(k.as_bytes()).unwrap();
                    model.remove(&k);
                    t.commit().unwrap()
                } else {
                    model.insert(k.clone(), format!("{i}"));
                    put(&e, &k, &format!("{i}"))
                };
                states.push((ts, model.clone()));
            }
            drop(e);
            p.sim_fs().crash();
            let e = engine_on(&p, opts()).unwrap();
            let want: Vec<(String, String)> = model.clone().into_iter().collect();
            assert_eq!(
                scan_all(&e.begin()),
                want,
                "history {history} redo {redo_bytes}"
            );
            // What the history keeps reads as it was.
            for (ts, m) in states.iter().rev().take(history as usize) {
                let t = e
                    .begin_with(TxnOptions {
                        at: Some(*ts),
                        ..TxnOptions::default()
                    })
                    .unwrap();
                let m: Vec<(String, String)> = m.clone().into_iter().collect();
                assert_eq!(
                    scan_all(&t),
                    m,
                    "history {history} redo {redo_bytes} at {ts}"
                );
            }
            // A few versions a key, not the log's 600.
            let versions = e.version_count().unwrap();
            assert!(
                versions <= 12 * (history + 3),
                "history {history} redo {redo_bytes}: {versions} versions"
            );
        }
    }
}

#[test]
fn crash_at_every_io_point() {
    for mode in [CrashMode::DropUnsynced, CrashMode::Torn] {
        harness::run("txn_crash_at_every_io_point", 3, |seed| {
            type Model = BTreeMap<Vec<u8>, Vec<u8>>;
            let run = |p: &Arc<SimPlatform>| -> (Vec<Model>, usize) {
                let rng = SplitMix64::new(seed);
                let mut states = vec![Model::new()];
                let mut acked = 0;
                let _ = (|| -> Result<(), Error> {
                    let e = engine_on(p, opts())?;
                    let mut model = Model::new();
                    for i in 1..=12 {
                        let mut t = e.begin();
                        for _ in 0..4 {
                            let k = format!("k{}", rng.below(10)).into_bytes();
                            if rng.below(3) == 0 {
                                t.delete(&k)?;
                                model.remove(&k);
                            } else {
                                t.put(&k, &[i as u8; 50])?;
                                model.insert(k, vec![i as u8; 50]);
                            }
                        }
                        states.push(model.clone());
                        t.commit()?;
                        acked = i;
                    }
                    Ok(())
                })();
                (states, acked)
            };
            let dry = Arc::new(SimPlatform::new(seed));
            let (states, _) = run(&dry);
            let total = dry.sim_fs().op_count();
            for n in 1..=total {
                let p = Arc::new(SimPlatform::new(seed));
                p.sim_fs().set_faults(Faults {
                    crash_mode: mode,
                    ..Faults::default()
                });
                p.sim_fs().crash_after_ops(n);
                let (_, acked) = run(&p);
                let e =
                    engine_on(&p, opts()).unwrap_or_else(|err| panic!("{mode:?} op {n}: {err}"));
                let k: usize = e.visible().to_string().parse().unwrap();
                assert!(
                    k >= acked && k < states.len(),
                    "{mode:?} op {n}: at {k}, acked {acked}"
                );
                let got: Model = e
                    .begin()
                    .scan(Bound::Unbounded, Bound::Unbounded)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                assert!(
                    got == states[k],
                    "{mode:?} op {n}: state is not that of commit {k}"
                );
            }
        });
    }
}

#[test]
fn a_queue_s_range_vacuum_survives_a_crash_at_every_io_point() {
    // Keys put, deleted, now and then put again (a queue's jobs: the
    // embedding queue's pattern), the range vacuumed after each commit,
    // a whole vacuum now and then: a crash anywhere leaves a commit's
    // state — no deleted key back.  (A commit's leaf filter drops a
    // version under a tombstone without logging; the vacuum that then
    // removes the tombstone must take what replay brings back too.)
    for mode in [CrashMode::DropUnsynced, CrashMode::Torn] {
        harness::run("txn_queue_vacuum_crash", 3, |seed| {
            type Model = BTreeMap<Vec<u8>, Vec<u8>>;
            let run = |p: &Arc<SimPlatform>| -> (Vec<Model>, usize) {
                let rng = SplitMix64::new(seed);
                let mut states = vec![Model::new()];
                let mut acked = 0;
                let _ = (|| -> Result<(), Error> {
                    let e = engine_on(p, opts())?;
                    let mut model = Model::new();
                    for i in 1..=24 {
                        let mut t = e.begin();
                        // Every commit writes (a timestamp of its own).
                        t.put(b"m", &[i as u8])?;
                        model.insert(b"m".to_vec(), vec![i as u8]);
                        for _ in 0..8 + rng.below(24) {
                            let k = format!("q{:03}{}", rng.below(120), rng.below(2)).into_bytes();
                            if model.contains_key(&k) && rng.below(4) != 0 {
                                t.delete(&k)?;
                                model.remove(&k);
                            } else {
                                let v = vec![i as u8; 60 + rng.below(60) as usize];
                                t.put(&k, &v)?;
                                model.insert(k, v);
                            }
                        }
                        states.push(model.clone());
                        t.commit()?;
                        acked = i;
                        // Now and then, as the queue's rounds do (commits
                        // between thin the leaves they rewrite first).
                        if rng.below(4) == 0 {
                            e.vacuum_range(b"q", b"r")?;
                        }
                        if i % 9 == 0 {
                            e.vacuum()?;
                        }
                    }
                    Ok(())
                })();
                (states, acked)
            };
            let dry = Arc::new(SimPlatform::new(seed));
            let (states, _) = run(&dry);
            let total = dry.sim_fs().op_count();
            for n in 1..=total {
                let p = Arc::new(SimPlatform::new(seed));
                p.sim_fs().set_faults(Faults {
                    crash_mode: mode,
                    ..Faults::default()
                });
                p.sim_fs().crash_after_ops(n);
                let (_, acked) = run(&p);
                let e =
                    engine_on(&p, opts()).unwrap_or_else(|err| panic!("{mode:?} op {n}: {err}"));
                let k: usize = e.visible().to_string().parse().unwrap();
                assert!(
                    k >= acked && k < states.len(),
                    "{mode:?} op {n}: at {k}, acked {acked}"
                );
                let got: Model = e
                    .begin()
                    .scan(Bound::Unbounded, Bound::Unbounded)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                assert!(
                    got == states[k],
                    "{mode:?} op {n}: state is not that of commit {k}"
                );
            }
        });
    }
}

/// Reads by key at snapshots old and new give the model's value: keys
/// written, overwritten and deleted at several snapshots, keys never
/// written between them (of the same length: the entry after one is the
/// next key's), and keys whose every version is newer than the snapshot
/// — each read's first version found without a range where it settles
/// the read, the versions walked where not.
#[test]
fn reads_by_key_at_snapshots_follow_the_model() {
    let (_p, e) = engine();
    let key = |i: u32| format!("k{i:05}");
    let mut model: BTreeMap<String, String> = BTreeMap::new();
    let mut snapshots = Vec::new();
    let rng = SplitMix64::new(9);
    for round in 0..5u32 {
        let mut t = e.begin();
        for _ in 0..600 {
            // Even keys only: the odd ones are never written.
            let k = key(rng.below(1000) as u32 * 2);
            if rng.below(5) == 0 {
                t.delete(k.as_bytes()).unwrap();
                model.remove(&k);
            } else {
                let v = format!("v{round}-{}", rng.below(1000));
                t.put(k.as_bytes(), v.as_bytes()).unwrap();
                model.insert(k, v);
            }
        }
        t.commit().unwrap();
        snapshots.push((e.begin(), model.clone()));
    }
    for (t, at) in &snapshots {
        for i in 0..2000 {
            let k = key(i);
            assert_eq!(get(t, &k), at.get(&k).cloned(), "{k}");
        }
    }
}
