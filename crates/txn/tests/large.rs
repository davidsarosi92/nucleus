// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Large transactions (PLAN.md §M14.11 L5b, §M14.20 V11): writes past the
//! memory budget spill into the store as intents; the transaction reads
//! them, commits them atomically (one status record: no write written
//! twice), or drops them — and a crash anywhere leaves a state some commit
//! left; vacuum makes committed intents versions and removes the rest.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nucleus_platform::harness;
use nucleus_platform::sim::{CrashMode, Faults, SimPlatform};
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::StoreOptions;
use nucleus_txn::{Engine, EngineOptions, Error, Isolation, TxnOptions};

/// A budget small enough that a few dozen writes spill.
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
        txn_memory: 2048,
        wal_minimal: true,
        replication: false,
    }
}

fn engine_on(p: &Arc<SimPlatform>, opts: EngineOptions) -> Result<Engine, Error> {
    Engine::open(Arc::clone(p) as Arc<dyn Platform>, Path::new("/db"), opts)
}

fn key(i: usize) -> Vec<u8> {
    format!("k{i:06}").into_bytes()
}

fn all(e: &Engine) -> BTreeMap<Vec<u8>, Vec<u8>> {
    e.begin()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_transaction_past_its_budget_reads_and_commits_its_writes() {
    let p = Arc::new(SimPlatform::new(1));
    let e = engine_on(&p, opts()).unwrap();
    let mut t = e.begin();
    t.put(b"\x00first", b"zero-prefixed").unwrap();
    for i in 0..2000 {
        t.put(&key(i), format!("v{i}").as_bytes()).unwrap();
    }
    assert!(e.intent_count().unwrap() > 1000, "the writes spilled");
    // Its own writes, spilled or not: overwritten, deleted, read back.
    t.put(&key(5), b"again").unwrap();
    t.delete(&key(6)).unwrap();
    for i in 0..2000 {
        t.put(&key(i + 10_000), b"more").unwrap();
    }
    t.put(&key(7), b"after the second spill").unwrap();
    assert_eq!(t.get(&key(5)).unwrap().as_deref(), Some(&b"again"[..]));
    assert_eq!(t.get(&key(6)).unwrap(), None);
    assert_eq!(t.get(&key(1999)).unwrap().as_deref(), Some(&b"v1999"[..]));
    let seen: Vec<_> = t
        .scan(Bound::Included(&key(4)), Bound::Excluded(&key(9)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        seen,
        vec![
            (key(4), b"v4".to_vec()),
            (key(5), b"again".to_vec()),
            (key(7), b"after the second spill".to_vec()),
            (key(8), b"v8".to_vec()),
        ]
    );
    // Others see none of it before the commit.
    assert!(all(&e).is_empty());
    let before = e.begin();
    t.commit().unwrap();
    assert!(
        before
            .scan(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .next()
            .is_none()
    );
    // After it: all of it, its intents read as versions.
    let got = all(&e);
    assert_eq!(got.len(), 1 + 1999 + 2000);
    assert_eq!(got[&key(5)], b"again");
    assert_eq!(got[&key(7)], b"after the second spill");
    assert_eq!(got[&b"\x00first"[..]], b"zero-prefixed");
    assert!(!got.contains_key(&key(6)));
    assert!(e.intent_count().unwrap() > 0, "not written twice");
    // After reopening, the same; vacuum makes them versions.
    drop(before);
    drop(e);
    let e = engine_on(&p, opts()).unwrap();
    assert_eq!(all(&e), got);
    e.vacuum().unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    assert_eq!(all(&e), got);
    drop(e);
    let e = engine_on(&p, opts()).unwrap();
    assert_eq!(all(&e), got);
}

#[test]
fn rolled_back_or_dropped_spills_leave_nothing() {
    let p = Arc::new(SimPlatform::new(2));
    let e = engine_on(&p, opts()).unwrap();
    let mut t = e.begin();
    for i in 0..1000 {
        t.put(&key(i), b"x").unwrap();
    }
    assert!(e.intent_count().unwrap() > 0);
    t.rollback();
    assert_eq!(e.intent_count().unwrap(), 0);
    {
        let mut t = e.begin();
        for i in 0..1000 {
            t.put(&key(i), b"y").unwrap();
        }
    }
    assert_eq!(e.intent_count().unwrap(), 0);
    assert!(all(&e).is_empty());
    // A crash with spilled writes: dropped on opening.
    let mut t = e.begin();
    for i in 0..1000 {
        t.put(&key(i), b"z").unwrap();
    }
    std::mem::forget(t);
    drop(e);
    p.sim_fs().crash();
    let e = engine_on(&p, opts()).unwrap();
    // Aborted: passed over by readers, then swept.
    assert!(all(&e).is_empty());
    let mut w = e.begin();
    w.put(&key(3), b"after").unwrap();
    w.commit().unwrap();
    e.vacuum().unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    assert_eq!(all(&e).len(), 1);
}

#[test]
fn conflicts_with_spilled_writes_either_way() {
    let p = Arc::new(SimPlatform::new(3));
    let e = engine_on(&p, opts()).unwrap();
    let mut big = e.begin();
    for i in 0..1000 {
        big.put(&key(i), b"big").unwrap();
    }
    // A spilled key: another writer conflicts with it (at the write, and
    // at the commit if it got past that).
    let mut small = e.begin();
    assert!(matches!(
        small.put(&key(3), b"small"),
        Err(Error::Conflict { .. })
    ));
    let mut other = e.begin();
    other.put(&key(5000), b"other").unwrap();
    other.commit().unwrap();
    // A key someone committed after the big one began: its spill (or its
    // commit) fails.
    let mut c = e.begin();
    c.put(&key(4000), b"c").unwrap();
    c.commit().unwrap();
    let mut failed = false;
    for i in 1000..3000 {
        if big
            .put(&key(if i == 1500 { 4000 } else { i }), b"big")
            .is_err()
        {
            failed = true;
            break;
        }
    }
    if failed {
        drop(big); // doomed: its spilled writes go with it
    } else {
        assert!(big.commit().is_err());
    }
    assert_eq!(e.intent_count().unwrap(), 0);
    assert_eq!(all(&e).len(), 2);
}

#[test]
fn put_new_finds_what_is_there_across_runs_of_new_keys_and_spills() {
    // A bulk insert in key order: one look at the tree covers the run of
    // keys up to its next entry — not past an existing key, a spill (its
    // own intents enter the tree) or a key someone commits meanwhile.
    let p = Arc::new(SimPlatform::new(4));
    let e = engine_on(&p, opts()).unwrap();
    let mut setup = e.begin();
    for i in [100, 200, 900] {
        setup.put(&key(i), b"old").unwrap();
    }
    setup.commit().unwrap();
    let mut t = e.begin();
    for i in 0..600 {
        let fresh = t.put_new(&key(i), b"new").unwrap();
        assert_eq!(fresh, i != 100 && i != 200, "key {i}");
        if i == 300 {
            assert!(e.intent_count().unwrap() > 0, "the writes spilled");
            // Its own: held, or spilled (before and after the existing
            // key the run looked at stopped at).
            for k in [299, 250, 5] {
                assert!(!t.put_new(&key(k), b"again").unwrap(), "key {k}");
            }
        }
    }
    assert!(!t.put_new(&key(900), b"new").unwrap(), "the run's end");
    t.commit().unwrap();
    let rows = all(&e);
    assert_eq!(rows.len(), 601);
    assert_eq!(rows[&key(100)], b"old");
    assert_eq!(rows[&key(5)], b"new");

    // A key committed after the snapshot, inside a run already looked at:
    // the commit (or the spill before it) conflicts, as without the run.
    let mut t = e.begin();
    assert!(t.put_new(&key(1000), b"t").unwrap());
    let mut other = e.begin();
    other.put(&key(1005), b"other").unwrap();
    other.commit().unwrap();
    let mut failed = false;
    for i in 1001..1100 {
        match t.put_new(&key(i), b"t") {
            Ok(fresh) => assert!(fresh),
            Err(Error::Conflict { .. }) => {
                failed = true;
                break;
            }
            Err(err) => panic!("{err}"),
        }
    }
    if !failed {
        assert!(matches!(t.commit(), Err(Error::Conflict { .. })));
    }
    let rows = all(&e);
    assert_eq!(rows[&key(1005)], b"other");
    assert!(!rows.contains_key(&key(1000)));
}

#[test]
fn serializable_reads_validate_against_a_large_commit() {
    let p = Arc::new(SimPlatform::new(4));
    let e = engine_on(&p, opts()).unwrap();
    let reader = e
        .begin_with(TxnOptions {
            isolation: Isolation::Serializable,
            ..TxnOptions::default()
        })
        .unwrap();
    assert_eq!(reader.get(&key(500)).unwrap(), None);
    let mut big = e.begin();
    for i in 0..1000 {
        big.put(&key(i), b"big").unwrap();
    }
    big.commit().unwrap();
    let mut reader = reader;
    reader.put(b"elsewhere", b"x").unwrap();
    assert!(matches!(reader.commit(), Err(Error::Conflict { .. })));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn readers_see_a_large_commit_all_at_once() {
    let p = Arc::new(SimPlatform::new(5));
    let e = engine_on(&p, opts()).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (e, done) = (e.clone(), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut saw_all = false;
            while !done.load(Ordering::Acquire) || !saw_all {
                let n = e
                    .begin()
                    .scan(Bound::Unbounded, Bound::Unbounded)
                    .unwrap()
                    .count();
                assert!(n == 0 || n == 5000, "a partial commit: {n} keys");
                saw_all = n == 5000;
            }
        })
    };
    let mut t = e.begin();
    for i in 0..5000 {
        t.put(&key(i), b"v").unwrap();
    }
    t.commit().unwrap();
    done.store(true, Ordering::Release);
    reader.join().unwrap();
}

#[test]
fn crash_at_every_io_point_with_large_transactions() {
    for mode in [CrashMode::DropUnsynced, CrashMode::Torn] {
        harness::run("txn_large_crash_at_every_io_point", 2, |seed| {
            type Model = BTreeMap<Vec<u8>, Vec<u8>>;
            let run = |p: &Arc<SimPlatform>| -> (Vec<Model>, usize) {
                let rng = SplitMix64::new(seed);
                let mut states = vec![Model::new()];
                let mut acked = 0;
                let _ = (|| -> Result<(), Error> {
                    let e = engine_on(p, opts())?;
                    let mut model = Model::new();
                    for i in 1..=4 {
                        let mut t = e.begin();
                        // Every other transaction is large enough to spill.
                        let n = if i % 2 == 0 { 120 } else { 5 };
                        for _ in 0..n {
                            let k = key(rng.below(150) as usize);
                            if rng.below(4) == 0 {
                                t.delete(&k)?;
                                model.remove(&k);
                            } else {
                                t.put(&k, &[i as u8; 40])?;
                                model.insert(k, vec![i as u8; 40]);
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
            for n in (1..=total).step_by(3) {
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
                assert!(
                    all(&e) == states[k],
                    "{mode:?} op {n}: state is not that of commit {k}"
                );
                e.vacuum().unwrap();
                assert!(
                    all(&e) == states[k],
                    "{mode:?} op {n}: vacuum changed the state"
                );
                assert_eq!(
                    e.intent_count().unwrap(),
                    0,
                    "{mode:?} op {n}: intents left after vacuum"
                );
                assert_eq!(e.side_count().unwrap(), 0, "{mode:?} op {n}: side area");
            }
        });
    }
}

/// Reads `(start, end)` a chunk at a time — chunks of at most `entries`
/// entries, ended early past `bytes`.
fn chunked(
    t: &nucleus_txn::Transaction,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
    entries: usize,
    bytes: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut scan = t.scan(start, end).unwrap();
    let mut chunk = nucleus_txn::Chunk::new();
    let mut out = Vec::new();
    while scan.next_chunk(&mut chunk, entries, bytes).unwrap() {
        assert!(chunk.len() <= entries.max(1));
        out.extend(chunk.iter().map(|(k, v)| (k.to_vec(), v.to_vec())));
    }
    out
}

/// Reads `(start, end)` as a row table's scan does: visits where the scan
/// gives them (each entry refused one time in `refuse`), else a chunk at a
/// time — the keys of both decoded after.
fn visited(
    t: &nucleus_txn::Transaction,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
    entries: usize,
    refuse: u64,
    rng: &SplitMix64,
) -> (Vec<(Vec<u8>, Vec<u8>)>, usize) {
    let mut scan = t.scan(start, end).unwrap();
    scan.escaped_keys();
    let mut chunk = nucleus_txn::Chunk::new();
    let mut out = Vec::new();
    let mut visits = 0;
    loop {
        let mut got = Vec::new();
        let given = scan
            .visit(entries, &mut |k, v| {
                if refuse > 0 && rng.below(refuse) == 0 {
                    return false;
                }
                let mut user = Vec::new();
                nucleus_txn::mvcc::unescape_onto(k, &mut user).expect("an escaped key");
                got.push((user, v.to_vec()));
                true
            })
            .unwrap();
        assert!(got.len() <= entries.max(1));
        assert_eq!(given.unwrap_or(0), got.len());
        out.extend(got);
        if given.is_some_and(|g| g > 0) {
            visits += 1;
            continue;
        }
        if !scan.next_chunk(&mut chunk, entries, usize::MAX).unwrap() {
            break;
        }
        let mut user = Vec::new();
        for i in 0..chunk.len() {
            chunk.user_key_into(i, &mut user).unwrap();
            out.push((user.clone(), chunk.value(i).to_vec()));
        }
    }
    (out, visits)
}

#[test]
fn visits_read_what_scans_read() {
    // Versions, deletions, keys with zero bytes (escaped), values too long
    // for their cells, and versions committed after the reader began: a
    // row table's scan by visits — each entry where it lies, some refused
    // and read by chunk instead — gives the scan's entries.
    let p = Arc::new(SimPlatform::new(17));
    let e = engine_on(
        &p,
        EngineOptions {
            txn_memory: 1 << 26,
            ..opts()
        },
    )
    .unwrap();
    let rng = SplitMix64::new(5);
    let key = |i: usize| {
        let mut k = format!("v{i:05}").into_bytes();
        if i.is_multiple_of(3) {
            k.extend_from_slice(&[0, (i % 5) as u8]);
        }
        k
    };
    for round in 0..4 {
        let mut t = e.begin();
        for _ in 0..400 {
            let i = rng.below(600) as usize;
            match rng.below(6) {
                0 => t.delete(&key(i)).unwrap(),
                1 => t.put(&key(i), &vec![b'x'; 3000 + i]).unwrap(),
                _ => t.put(&key(i), format!("r{round}-{i}").as_bytes()).unwrap(),
            }
        }
        t.commit().unwrap();
    }
    let reader = e.begin();
    // Newer than the reader's snapshot: passed over.
    let mut later = e.begin();
    for i in (0..600).step_by(2) {
        later.put(&key(i), b"later").unwrap();
    }
    later.commit().unwrap();
    let (lo, hi) = (key(40), key(410));
    let mut visits = 0;
    for (start, end) in [
        (Bound::Unbounded, Bound::Unbounded),
        (Bound::Included(&lo[..]), Bound::Excluded(&hi[..])),
        (Bound::Excluded(&lo[..]), Bound::Included(&hi[..])),
    ] {
        let want: Vec<_> = reader
            .scan(start, end)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!want.is_empty());
        for (entries, refuse) in [(1, 0), (7, 0), (64, 5), (1024, 0), (1024, 40)] {
            let (got, n) = visited(&reader, start, end, entries, refuse, &rng);
            assert_eq!(got, want, "{entries}/{refuse}");
            visits += n;
        }
    }
    assert!(visits > 0);
}

#[test]
fn escaped_scans_rank_committed_intents_as_scans_do() {
    // A row table's scan, keys left escaped, over side areas not yet
    // vacuumed (each leaf's entries ranked in place,
    // `Scan::refill_escaped_merged`): a large commit's intents, versions
    // before and after it, deletes over it, values too long for their
    // cells, keys with zero bytes, a running large transaction's intents,
    // at snapshots before, between and after — in batches of any size,
    // what a scan gives.
    let p = Arc::new(SimPlatform::new(23));
    let e = engine_on(&p, opts()).unwrap();
    let rng = SplitMix64::new(9);
    let key = |i: usize| {
        let mut k = format!("w{i:05}").into_bytes();
        if i.is_multiple_of(4) {
            k.extend_from_slice(&[0, (i % 3) as u8]);
        }
        k
    };
    let value = |tag: &str, i: usize| {
        if i.is_multiple_of(11) {
            vec![b'L'; 2500 + i]
        } else {
            format!("{tag}-{i}").into_bytes()
        }
    };
    let mut seed = e.begin();
    for i in (0..400).step_by(2) {
        seed.put(&key(i), &value("seed", i)).unwrap();
    }
    seed.commit().unwrap();
    let before = e.begin();
    let mut big = e.begin();
    for i in 0..400 {
        if i % 9 == 0 {
            big.delete(&key(i)).unwrap();
        } else {
            big.put(&key(i), &value("big", i)).unwrap();
        }
    }
    assert!(e.intent_count().unwrap() > 300);
    big.commit().unwrap();
    let between = e.begin();
    let mut small = e.begin();
    for _ in 0..60 {
        let i = rng.below(400) as usize;
        if rng.below(3) == 0 {
            small.delete(&key(i)).unwrap();
        } else {
            small.put(&key(i), &value("small", i)).unwrap();
        }
    }
    small.commit().unwrap();
    let after = e.begin();
    // Intents of a transaction still running: passed over.
    let mut running = e.begin();
    for i in 400..700 {
        running.put(&key(i), &value("running", i)).unwrap();
    }
    assert!(e.intent_count().unwrap() > 500);
    let (lo, hi) = (key(37), key(333));
    for reader in [&before, &between, &after] {
        for (start, end) in [
            (Bound::Unbounded, Bound::Unbounded),
            (Bound::Included(&lo[..]), Bound::Excluded(&hi[..])),
            (Bound::Excluded(&lo[..]), Bound::Included(&hi[..])),
        ] {
            let want: Vec<_> = reader
                .scan(start, end)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            for entries in [1, 2, 7, 64, 1024] {
                let (got, _) = visited(reader, start, end, entries, 0, &rng);
                assert_eq!(got, want, "{entries}");
            }
        }
    }
    drop(running);
}

#[test]
fn chunked_scans_read_what_scans_read() {
    // Versions, deletions, a spilled transaction's side area, another
    // committed one's not yet resolved, and the reader's own writes: a
    // chunked scan of any range, in chunks of any size, gives the scan's
    // entries.
    let p = Arc::new(SimPlatform::new(7));
    let e = engine_on(&p, opts()).unwrap();
    let rng = SplitMix64::new(11);
    for round in 0..4 {
        let mut t = e.begin();
        for _ in 0..300 {
            let i = rng.below(500) as usize;
            if rng.below(4) == 0 {
                t.delete(&key(i)).unwrap();
            } else {
                t.put(&key(i), format!("r{round}-{i}").as_bytes()).unwrap();
            }
        }
        t.commit().unwrap();
    }
    let mut t = e.begin();
    for i in (0..500).step_by(3) {
        t.put(&key(i), b"own").unwrap();
    }
    for i in (0..500).step_by(7) {
        t.delete(&key(i)).unwrap();
    }
    let (lo, hi) = (key(40), key(410));
    for (start, end) in [
        (Bound::Unbounded, Bound::Unbounded),
        (Bound::Included(&lo[..]), Bound::Excluded(&hi[..])),
        (Bound::Excluded(&lo[..]), Bound::Included(&hi[..])),
    ] {
        let want: Vec<_> = t.scan(start, end).unwrap().map(Result::unwrap).collect();
        assert!(!want.is_empty());
        for (entries, bytes) in [
            (1, usize::MAX),
            (3, usize::MAX),
            (1024, 64),
            (1024, 1 << 20),
        ] {
            assert_eq!(
                chunked(&t, start, end, entries, bytes),
                want,
                "{entries}/{bytes}"
            );
        }
    }
}

#[test]
fn committed_intents_rank_with_versions_through_vacuum() {
    let p = Arc::new(SimPlatform::new(7));
    let e = engine_on(&p, opts()).unwrap();
    let mut seed = e.begin();
    seed.put(&key(1), b"v0").unwrap();
    seed.commit().unwrap();
    let at_v0 = e.begin();
    let mut late = e.begin(); // a writer from before the big commit
    // A large commit: key 1 (among many) an intent committed at its time.
    let mut big = e.begin();
    for i in 0..500 {
        big.put(&key(i), b"big").unwrap();
    }
    assert!(e.intent_count().unwrap() > 400);
    big.commit().unwrap();
    let at_big = e.begin();
    // A small commit over it: a version newer than the intent.
    let mut small = e.begin();
    small.put(&key(1), b"small").unwrap();
    small.commit().unwrap();
    let at_small = e.begin();
    let check = |what: &str| {
        assert_eq!(
            at_v0.get(&key(1)).unwrap().as_deref(),
            Some(&b"v0"[..]),
            "{what}"
        );
        assert_eq!(at_v0.get(&key(2)).unwrap(), None, "{what}");
        assert_eq!(
            at_big.get(&key(1)).unwrap().as_deref(),
            Some(&b"big"[..]),
            "{what}"
        );
        assert_eq!(
            at_small.get(&key(1)).unwrap().as_deref(),
            Some(&b"small"[..]),
            "{what}"
        );
        assert_eq!(
            at_small.get(&key(2)).unwrap().as_deref(),
            Some(&b"big"[..]),
            "{what}"
        );
        let seen: Vec<_> = at_big
            .scan(Bound::Included(&key(0)), Bound::Excluded(&key(3)))
            .unwrap()
            .map(|r| r.unwrap().1)
            .collect();
        assert_eq!(seen, vec![b"big".to_vec(); 3], "{what}");
        let seen: Vec<_> = at_small
            .scan(Bound::Included(&key(0)), Bound::Excluded(&key(3)))
            .unwrap()
            .map(|r| r.unwrap().1)
            .collect();
        assert_eq!(
            seen,
            vec![b"big".to_vec(), b"small".to_vec(), b"big".to_vec()],
            "{what}"
        );
    };
    check("intents");
    // A writer that began before the big commit conflicts with its intents.
    assert!(matches!(
        late.put(&key(7), b"late"),
        Err(Error::Conflict { .. })
    ));
    drop(late);
    e.vacuum().unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    check("versions");
    drop((at_v0, at_big, at_small));
    let latest = all(&e);
    assert_eq!(latest[&key(1)], b"small");
    assert_eq!(latest.len(), 500);
}

/// A key a large commit wrote, deleted by a small one, stays deleted when
/// later commits rewrite its leaf before vacuum makes the intent a
/// version (found as a dropped table back after a bulk load: the
/// tombstone collected as nothing under it, the intent showing again).
#[test]
fn a_delete_over_an_unmade_intent_stays() {
    let p = Arc::new(SimPlatform::new(11));
    let e = engine_on(&p, opts()).unwrap();
    let mut big = e.begin();
    for i in 0..500 {
        big.put(&key(i), b"big").unwrap();
    }
    assert!(e.intent_count().unwrap() > 400);
    big.commit().unwrap();
    let mut del = e.begin();
    del.delete(&key(1)).unwrap();
    del.commit().unwrap();
    // Commits around it, rewriting its leaf with the tombstone below the
    // watermark.
    for round in 0..3 {
        let mut t = e.begin();
        t.put(&key(0), format!("r{round}").as_bytes()).unwrap();
        t.put(&key(2), format!("r{round}").as_bytes()).unwrap();
        t.commit().unwrap();
        assert_eq!(e.begin().get(&key(1)).unwrap(), None, "round {round}");
    }
    e.vacuum().unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    assert_eq!(e.begin().get(&key(1)).unwrap(), None);
    assert_eq!(all(&e).len(), 499);
}

#[test]
fn an_older_engines_side_area_is_moved_into_versions() {
    use nucleus_txn::mvcc::{encode_value, side_key, status_key};
    let p = Arc::new(SimPlatform::new(8));
    {
        let e = engine_on(&p, opts()).unwrap();
        let mut t = e.begin();
        t.put(&key(0), b"before").unwrap();
        t.commit().unwrap();
        // What an older engine left: transaction 5's side area committed
        // at 9 (its status record), transaction 6's never committed.
        let mut ops = Vec::new();
        for i in 0..50 {
            ops.push((side_key(5, &key(i)), Some(encode_value(Some(b"old")))));
            ops.push((
                side_key(6, &key(i + 100)),
                Some(encode_value(Some(b"gone"))),
            ));
        }
        ops.push((status_key(5), Some(2u64.to_be_bytes().to_vec())));
        let lsn = e
            .store()
            .write(&nucleus_storage::Batch { meta: 2, ops })
            .unwrap();
        e.store().wait_durable(lsn).unwrap();
    }
    let e = engine_on(&p, opts()).unwrap();
    assert_eq!(e.side_count().unwrap(), 0);
    let got = all(&e);
    assert_eq!(got.len(), 50);
    assert_eq!(got[&key(0)], b"old");
    assert!(!got.contains_key(&key(100)));
    // New ids are past the old ones.
    let mut t = e.begin();
    for i in 0..300 {
        t.put(&key(i + 1000), b"new").unwrap();
    }
    t.commit().unwrap();
    assert_eq!(all(&e).len(), 350);
}

#[test]
fn a_stopped_vacuum_goes_on_where_it_stopped() {
    let p = Arc::new(SimPlatform::new(11));
    let e = engine_on(&p, opts()).unwrap();
    let mut big = e.begin();
    for i in 0..600 {
        big.put(&key(i), b"big").unwrap();
    }
    big.commit().unwrap();
    let intents = e.intent_count().unwrap();
    assert!(intents > 500);
    assert!(e.intents_pending());
    // Stopped after its first batch: some intents made versions, the
    // status kept.
    let mut batches = 0;
    e.vacuum_paced(64, &mut || {
        batches += 1;
        false
    })
    .unwrap();
    assert_eq!(batches, 1);
    let left = e.intent_count().unwrap();
    assert!(left < intents && left > 0, "{left} of {intents}");
    assert!(e.intents_pending());
    // A transaction committing meanwhile, its writes among the rest.
    let mut small = e.begin();
    small.put(&key(5), b"small").unwrap();
    small.put(&key(590), b"small").unwrap();
    small.commit().unwrap();
    // Gone on from there to the end: every intent a version, the status
    // gone, every value as committed.
    e.vacuum_paced(64, &mut || true).unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    assert!(!e.intents_pending());
    let rows = all(&e);
    assert_eq!(rows.len(), 600);
    for i in 0..600 {
        let want: &[u8] = if i == 5 || i == 590 { b"small" } else { b"big" };
        assert_eq!(rows[&key(i)], want, "key {i}");
    }
    let before = e.activity();
    assert_eq!(e.running(), 0);
    let r = e.begin();
    assert_eq!((e.activity(), e.running()), (before + 1, 1));
    drop(r);
    assert_eq!(e.running(), 0);
}

#[test]
fn intents_are_read_only_where_their_span_reaches() {
    let p = Arc::new(SimPlatform::new(17));
    let e = engine_on(&p, opts()).unwrap();
    let mut model = BTreeMap::new();
    let mut base = e.begin();
    for i in 0..1000 {
        base.put(&key(i), b"base").unwrap();
        model.insert(key(i), b"base".to_vec());
    }
    base.commit().unwrap();
    e.vacuum().unwrap();
    let before = e.begin(); // a snapshot older than A's commit
    // A: committed, its intents unresolved over k000200..=k000399.
    // The spans' edges written first, so they spill (the writes after the
    // last spill are versions at the commit, not intents).
    let mut a = e.begin();
    for i in [200, 399].into_iter().chain(201..399) {
        a.put(&key(i), b"a").unwrap();
        model.insert(key(i), b"a".to_vec());
    }
    a.commit().unwrap();
    // A writer of a key B is about to spill: it conflicts at its commit.
    let mut inside = e.begin();
    inside.put(&key(650), b"c").unwrap();
    // B: running, its intents over k000600..=k000799.
    let mut b = e.begin();
    for i in [600, 799].into_iter().chain(601..799) {
        b.put(&key(i), b"b").unwrap();
    }
    assert!(e.intent_count().unwrap() >= 300, "both spilled");
    let check = |e: &Engine, model: &BTreeMap<Vec<u8>, Vec<u8>>| {
        let t = e.begin();
        let k = |i: usize| key(i);
        // Ranges ending and starting at the spans' edges, inside, between.
        let ranges = [
            (Bound::Unbounded, Bound::Unbounded),
            (Bound::Unbounded, Bound::Excluded(k(200))),
            (Bound::Unbounded, Bound::Included(k(200))),
            (Bound::Excluded(k(399)), Bound::Unbounded),
            (Bound::Included(k(399)), Bound::Excluded(k(600))),
            (Bound::Excluded(k(150)), Bound::Excluded(k(250))),
            (Bound::Excluded(k(199)), Bound::Included(k(210))),
            (Bound::Included(k(400)), Bound::Included(k(599))),
            (Bound::Included(k(650)), Bound::Excluded(k(900))),
        ];
        for (lo, hi) in ranges {
            let lo_ref = lo.as_ref().map(Vec::as_slice);
            let hi_ref = hi.as_ref().map(Vec::as_slice);
            let got: Vec<_> = t
                .scan(lo_ref, hi_ref)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let want: Vec<_> = model
                .range::<Vec<u8>, _>((lo.clone(), hi.clone()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(got, want, "{lo:?} .. {hi:?}");
        }
        for i in [0, 199, 200, 300, 399, 400, 599, 600, 700, 799, 800] {
            assert_eq!(t.get(&k(i)).unwrap().as_ref(), model.get(&k(i)), "{i}");
        }
    };
    check(&e, &model);
    // The older snapshot sees none of A.
    assert_eq!(
        before.get(&key(300)).unwrap().as_deref(),
        Some(&b"base"[..])
    );
    // Writers: inside B's span one conflicts (at its write, or at its
    // commit when it wrote first), one outside commits.
    assert!(inside.commit().is_err(), "a key B's running intents hold");
    let mut late = e.begin();
    assert!(late.put(&key(651), b"c").is_err());
    drop(late);
    let mut outside = e.begin();
    outside.put(&key(100), b"d").unwrap();
    outside.commit().unwrap();
    model.insert(key(100), b"d".to_vec());
    check(&e, &model);
    drop((b, before));
    // Reopened, A's span is not known: its intents read everywhere.
    drop(e);
    let e = engine_on(&p, opts()).unwrap();
    assert!(e.intent_count().unwrap() > 0, "A still unresolved");
    check(&e, &model);
    e.vacuum().unwrap();
    assert_eq!(e.intent_count().unwrap(), 0);
    check(&e, &model);
}

/// A vacuum logs the versions it makes of committed intents as moves —
/// their keys, not their values (issue #4) — which replay reads from the
/// tree: a crash anywhere, before, during or after vacuums and writes over
/// the same keys, recovers some commit's state, whatever recovery gathers
/// (`redo_bytes` none, small, the default).
#[test]
fn vacuums_survive_a_crash_at_every_io_point() {
    for (mode, redo_bytes) in [
        (CrashMode::DropUnsynced, 0),
        (CrashMode::Torn, 300),
        (CrashMode::DropUnsynced, nucleus_storage::store::REDO_BYTES),
    ] {
        let opts = || {
            let mut o = opts();
            o.store.redo_bytes = redo_bytes;
            o
        };
        harness::run("txn_large_vacuums_crash_at_every_io_point", 2, |seed| {
            type Model = BTreeMap<Vec<u8>, Vec<u8>>;
            let run = |p: &Arc<SimPlatform>| -> (Vec<Model>, usize, u64) {
                let rng = SplitMix64::new(seed);
                let mut states = vec![Model::new()];
                let (mut acked, mut moved) = (0, 0);
                let _ = (|| -> Result<(), Error> {
                    let e = engine_on(p, opts())?;
                    let mut model = Model::new();
                    for i in 1..=6usize {
                        let mut t = e.begin();
                        // Odd ones spill: their intents stay committed
                        // until a vacuum moves them.
                        let n = if i % 2 == 1 { 120 } else { 6 };
                        for _ in 0..n {
                            let k = key(rng.below(100) as usize);
                            if rng.below(5) == 0 {
                                t.delete(&k)?;
                                model.remove(&k);
                            } else {
                                let v = vec![i as u8; 30 + rng.below(40) as usize];
                                t.put(&k, &v)?;
                                model.insert(k, v);
                            }
                        }
                        states.push(model.clone());
                        t.commit()?;
                        acked = i;
                        if i % 2 == 0 {
                            moved += e.intent_count()?;
                            e.vacuum()?;
                        }
                    }
                    Ok(())
                })();
                (states, acked, moved)
            };
            let dry = Arc::new(SimPlatform::new(seed));
            let (states, acked, moved) = run(&dry);
            assert_eq!(acked, 6);
            assert!(moved > 100, "{moved} intents moved");
            let total = dry.sim_fs().op_count();
            for n in (1..=total).step_by(2) {
                let p = Arc::new(SimPlatform::new(seed));
                p.sim_fs().set_faults(Faults {
                    crash_mode: mode,
                    ..Faults::default()
                });
                p.sim_fs().crash_after_ops(n);
                let (_, acked, _) = run(&p);
                let e =
                    engine_on(&p, opts()).unwrap_or_else(|err| panic!("{mode:?} op {n}: {err}"));
                let k: usize = e.visible().to_string().parse().unwrap();
                assert!(
                    k >= acked && k < states.len(),
                    "{mode:?} op {n}: at {k}, acked {acked}"
                );
                assert!(
                    all(&e) == states[k],
                    "{mode:?} op {n}: state is not that of commit {k}"
                );
                e.vacuum().unwrap();
                assert!(all(&e) == states[k], "{mode:?} op {n}: vacuum");
                assert_eq!(e.intent_count().unwrap(), 0, "{mode:?} op {n}: intents");
            }
        });
    }
}

/// A platform that says it has `n` threads (the simulation's say one).
struct Threads(Arc<SimPlatform>, usize);

impl Platform for Threads {
    fn fs(&self) -> &dyn nucleus_platform::FileSystem {
        self.0.fs()
    }
    fn clock(&self) -> &dyn nucleus_platform::Clock {
        self.0.clock()
    }
    fn rng(&self) -> &dyn Rng {
        self.0.rng()
    }
    fn parallelism(&self) -> usize {
        self.1
    }
}

/// A whole vacuum sweeps the keyspace's parts a window at a time, one a
/// worker (issue #4), and leaves what one sweep in order leaves: the
/// committed intents made versions, the aborted ones and the versions no
/// snapshot sees gone, every key's value as it was — with keys holding
/// zeros (escaped) and a reader's snapshot holding versions back.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_whole_vacuum_sweeps_its_parts_on_workers() {
    // No checkpoint on the way: the crash below replays every batch.
    let opts = || EngineOptions {
        checkpoint_wal_bytes: 1 << 40,
        ..opts()
    };
    let run = |threads: usize| {
        let sim = Arc::new(SimPlatform::new(11));
        let p: Arc<dyn Platform> = Arc::new(Threads(Arc::clone(&sim), threads));
        let e = Engine::open(p, Path::new("/db"), opts()).unwrap();
        let value = |i: usize, what: &str| format!("{what}-{i:06}-{}", "x".repeat(40)).into_bytes();
        let zkey = |i: usize| {
            let mut k = key(i);
            k.insert(1, 0);
            k
        };
        let mut big = e.begin();
        for i in 0..30_000 {
            big.put(&key(i), &value(i, "big")).unwrap();
            if i % 7 == 0 {
                big.put(&zkey(i), &value(i, "zero")).unwrap();
            }
        }
        big.commit().unwrap();
        let mut aborted = e.begin();
        for i in (0..30_000).step_by(3) {
            aborted
                .put(format!("a{i:06}").as_bytes(), b"never")
                .unwrap();
        }
        // Versions over the intents: some kept for a snapshot, some not.
        for round in 0..3 {
            let mut t = e.begin();
            for i in (round..30_000).step_by(97) {
                if i % 2 == 0 {
                    t.delete(&key(i)).unwrap();
                } else {
                    t.put(&key(i), &value(i, "small")).unwrap();
                }
            }
            t.commit().unwrap();
        }
        let snapshot = e.begin();
        let mut t = e.begin();
        for i in (5..30_000).step_by(1001) {
            t.put(&key(i), b"after the snapshot").unwrap();
        }
        t.commit().unwrap();
        aborted.rollback();
        assert!(e.intent_count().unwrap() > 30_000);
        let before = all(&e);
        let seen = |t: &nucleus_txn::Transaction| -> Vec<(Vec<u8>, Vec<u8>)> {
            t.scan(Bound::Unbounded, Bound::Unbounded)
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let at_snapshot = seen(&snapshot);
        e.vacuum().unwrap();
        assert_eq!(e.intent_count().unwrap(), 0);
        assert_eq!(all(&e), before);
        assert_eq!(seen(&snapshot), at_snapshot);
        let kept = e.version_count().unwrap();
        // The vacuum's batches replayed after a crash: the same state.
        sim.sim_fs().crash();
        drop(snapshot);
        drop(e);
        let p: Arc<dyn Platform> = Arc::new(Threads(Arc::clone(&sim), threads));
        let e = Engine::open(p, Path::new("/db"), opts()).unwrap();
        assert_eq!(e.intent_count().unwrap(), 0);
        assert_eq!(all(&e), before);
        e.vacuum().unwrap();
        assert_eq!(all(&e), before);
        (before, kept, e.version_count().unwrap())
    };
    let one = run(1);
    let four = run(4);
    assert_eq!(one, four);
    // Versions only for the live keys once no snapshot holds them back.
    assert_eq!(four.2, four.0.len() as u64);
    assert!(four.1 > four.2);
}

/// gh #81: transactions on a disk that fills up.  A commit that finds no
/// room fails alone — large ones spilled into the store too — unless a
/// checkpoint makes room of the log; every one answered is there, also
/// after a crash.
#[test]
fn a_full_disk_fails_commits_not_the_engine() {
    let (mut failed, mut left_out) = (0, 0);
    for seed in 0..12 {
        let p = Arc::new(SimPlatform::new(seed));
        let fs = p.sim_fs();
        let rng = SplitMix64::new(seed ^ 0x81);
        let mut e = engine_on(&p, opts()).unwrap();
        let mut model = BTreeMap::new();
        for round in 0..250u64 {
            match rng.below(12) {
                0 => fs.set_capacity(Some(fs.used() + rng.below(2) * rng.below(100_000))),
                1 => fs.set_capacity(None),
                2 => {
                    if let Err(e) = e.vacuum() {
                        assert!(e.is_no_space(), "seed {seed}: {e}");
                    }
                }
                3 if rng.below(3) == 0 => {
                    drop(e);
                    fs.crash();
                    fs.set_capacity(None);
                    e = engine_on(&p, opts()).unwrap();
                }
                _ => {
                    let mut after = model.clone();
                    let mut t = e.begin();
                    let n = if rng.below(4) == 0 { 60 } else { 3 };
                    let wrote = (0..n).try_for_each(|_| {
                        let k = key(rng.below(400) as usize);
                        if rng.below(6) == 0 {
                            after.remove(&k);
                            return t.delete(&k);
                        }
                        let v = vec![round as u8; rng.below(700) as usize];
                        after.insert(k.clone(), v.clone());
                        t.put(&k, &v)
                    });
                    // (One whose write failed is not to be committed: tried
                    // now and then all the same.)
                    let half = wrote.is_err();
                    let done = match wrote {
                        Err(e) if rng.below(2) == 0 => Err(e),
                        _ => t.commit(),
                    };
                    match done {
                        Ok(_) => {
                            assert!(!half, "seed {seed}: half a transaction committed");
                            model = after;
                        }
                        Err(e) => {
                            assert!(half || e.is_no_space(), "seed {seed}: {e}");
                            failed += 1;
                            left_out += usize::from(half);
                        }
                    }
                }
            }
            if round % 10 == 0 {
                assert!(all(&e) == model, "seed {seed}, round {round}");
            }
        }
        fs.set_capacity(None);
        let mut t = e.begin();
        t.put(b"last", b"1").unwrap();
        t.commit().unwrap();
        model.insert(b"last".to_vec(), b"1".to_vec());
        assert!(all(&e) == model, "seed {seed}");
        e.vacuum().unwrap();
        drop(e);
        fs.crash();
        let e = engine_on(&p, opts()).unwrap();
        assert!(all(&e) == model, "seed {seed}, opened again");
        assert_eq!(e.intent_count().unwrap(), 0);
    }
    assert!(failed > 50 && left_out > 5, "{failed} {left_out}");
}

/// gh #81: just after a checkpoint too — nothing since it, yet the log's
/// files still there — a full disk is made room on by letting go of them.
#[test]
fn a_full_disk_right_after_a_checkpoint_has_the_logs_room() {
    let p = Arc::new(SimPlatform::new(1));
    let fs = p.sim_fs();
    let e = engine_on(&p, opts()).unwrap();
    let put = |n: usize, len: usize| {
        let mut t = e.begin();
        t.put(&key(n), &vec![7; len])?;
        t.commit()
    };
    for round in 0..200 {
        put(round % 10, 900).unwrap();
    }
    e.checkpoint().unwrap();
    // What the log's files take now, by letting go of them.
    let before = fs.used();
    e.empty_log().unwrap();
    let freed = before - fs.used();
    for round in 0..200 {
        put(round % 10, 900).unwrap();
    }
    e.checkpoint().unwrap();
    fs.set_capacity(Some(fs.used()));
    let mut done = 0;
    while done < 2000 && put(done % 10, 900).is_ok() {
        done += 1;
    }
    assert!(done == 2000, "{done} commits, {freed} bytes let go of");
}
