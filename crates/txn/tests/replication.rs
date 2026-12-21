// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The log decoded into commits (PLAN.md §M17.5 R1): under random work —
//! small and spilling transactions, savepoints rolled back, aborts,
//! deletes, the vacuum, checkpoints, a restart — the commits read from
//! the log are exactly what each commit wrote, in order; a reader
//! starting where `replication_start` says, while a large transaction
//! spills, gets every commit after its snapshot and nothing before; one
//! that stops and starts again from its restart point loses nothing.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::StoreOptions;
use nucleus_txn::decode::{Commit, LogReader, MemorySpace, Read};
use nucleus_txn::{Engine, EngineOptions, Timestamp};

fn opts() -> EngineOptions {
    EngineOptions {
        store: StoreOptions {
            cache_pages: 64,
            wal_segment_size: 1 << 14,
            ..Default::default()
        },
        checkpoint_wal_bytes: 1 << 16,
        history: 0,
        history_time: 0,
        // A few dozen writes spill.
        txn_memory: 2048,
        wal_minimal: true,
        replication: true,
    }
}

fn open(p: &Arc<SimPlatform>) -> Engine {
    Engine::open(Arc::clone(p) as Arc<dyn Platform>, Path::new("/db"), opts()).unwrap()
}

type Writes = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// One random transaction: committed (what it wrote, by key, last write
/// winning), or not.
fn transaction(e: &Engine, rng: &SplitMix64, n: usize) -> Option<(Timestamp, Writes)> {
    let mut t = e.begin();
    let mut writes = Writes::new();
    let big = rng.below(6) == 0;
    let count = if big {
        60 + rng.below(200) as usize
    } else {
        1 + rng.below(5) as usize
    };
    let mut saved: Option<Writes> = None;
    for i in 0..count {
        let k = format!("k{:04}", rng.below(300)).into_bytes();
        if rng.below(5) == 0 {
            t.delete(&k).unwrap();
            writes.insert(k, None);
        } else {
            let v = format!("v{n}.{i}").into_bytes();
            t.put(&k, &v).unwrap();
            writes.insert(k, Some(v));
        }
        // A savepoint now and then, rolled back or released.
        if saved.is_none() && rng.below(40) == 0 {
            t.savepoint().unwrap();
            saved = Some(writes.clone());
        } else if saved.is_some() && rng.below(20) == 0 {
            if rng.below(2) == 0 {
                t.rollback_to_savepoint().unwrap();
                writes = saved.take().unwrap();
            } else {
                t.release_savepoint();
                saved = None;
            }
        }
    }
    if rng.below(8) == 0 {
        t.rollback();
        return None;
    }
    match t.commit() {
        Ok(ts) => Some((ts, writes)),
        Err(nucleus_txn::Error::Conflict { .. }) => None,
        Err(e) => panic!("{e}"),
    }
}

/// A reader of `e`'s commits from `from` after `after`: on even seeds
/// its intents held in at most 512 bytes, the rest spilled (in memory
/// here) — the same commits either way.
fn read_from(e: &Engine, from: nucleus_storage::Lsn, after: Timestamp, seed: u64) -> LogReader {
    let mut r = e.read_commits(from, after);
    if seed.is_multiple_of(2) {
        r.spill_to(512, Box::new(|| Ok(Box::new(MemorySpace::default()))));
    }
    r
}

thread_local! {
    /// Commits read whose intents were spilled, on this thread.
    static SPILLED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every commit there is to read now, spilled writes gathered.
fn drain(r: &mut LogReader) -> Vec<Read> {
    let mut all = Vec::new();
    loop {
        let got = r.next(7, Duration::from_millis(1)).unwrap();
        if got.is_empty() {
            return all;
        }
        for mut g in got {
            if g.commit.spilled.is_some() {
                SPILLED.with(|n| n.set(n.get() + 1));
            }
            g.commit.gather().unwrap();
            all.push(g);
        }
        assert!(r.decoder().pending_bytes() <= 512 + 4096 || r.decoder().runs() == 0);
    }
}

fn commits(reads: &[Read]) -> Vec<(Timestamp, Writes)> {
    reads
        .iter()
        .map(|r| {
            let Commit { ts, writes, .. } = &r.commit;
            (*ts, writes.iter().cloned().collect())
        })
        .collect()
}

#[test]
fn the_log_decodes_into_what_each_commit_wrote() {
    for seed in 1..=12 {
        let p = Arc::new(SimPlatform::new(seed));
        let rng = SplitMix64::new(seed);
        let e = open(&p);
        let (start_ts, start_lsn) = e.replication_start(1).unwrap();
        let mut expected = Vec::new();
        let mut reader = read_from(&e, start_lsn, start_ts, seed);
        let mut read = Vec::new();
        for n in 0..120 {
            if let Some(c) = transaction(&e, &rng, n) {
                expected.push(c);
            }
            match rng.below(20) {
                0 => {
                    e.vacuum().unwrap();
                }
                1 => e.checkpoint().unwrap(),
                2 => {
                    // The reader catches up and moves its hold.
                    read.extend(drain(&mut reader));
                    e.hold_log(1, Some(reader.restart()));
                }
                _ => {}
            }
        }
        read.extend(drain(&mut reader));
        assert_eq!(commits(&read), expected, "seed {seed}");
        if seed.is_multiple_of(2) {
            assert!(
                SPILLED.with(|n| n.replace(0)) > 0,
                "seed {seed}: nothing spilled"
            );
        }
        // Every commit's timestamp one past the one before.
        for w in read.windows(2) {
            assert_eq!(u64::from(w[1].commit.ts), u64::from(w[0].commit.ts) + 1);
        }
    }
}

/// A replica starting while a large transaction spills: its snapshot,
/// then every commit after it — the large one's intents logged before
/// the start included.
#[test]
fn a_reader_starting_mid_transaction_gets_every_commit_after_its_snapshot() {
    for seed in 1..=8 {
        let p = Arc::new(SimPlatform::new(seed));
        let rng = SplitMix64::new(seed);
        let e = open(&p);
        let mut expected = Vec::new();
        for n in 0..30 {
            if let Some(c) = transaction(&e, &rng, n) {
                expected.push(c);
            }
        }
        e.checkpoint().unwrap();
        // A large transaction spills, then the replica starts.
        let mut big = e.begin();
        let mut big_writes = Writes::new();
        for i in 0..150 {
            let k = format!("big{i:04}").into_bytes();
            let v = format!("b{i}").into_bytes();
            big.put(&k, &v).unwrap();
            big_writes.insert(k, Some(v));
        }
        assert!(e.intent_count().unwrap() > 0, "it spilled");
        // Checkpoints while it spills, the log moving well past its
        // intents' segments: they are kept for a replica to come.
        for n in 100..110 {
            let mut t = e.begin();
            for i in 0..40 {
                t.put(format!("fill{n}.{i}").as_bytes(), &[n as u8; 200])
                    .unwrap();
            }
            t.commit().unwrap();
            e.checkpoint().unwrap();
        }
        let (snapshot, from) = e.replication_start(1).unwrap();
        // What the replica copies: the snapshot.
        let copied: BTreeMap<Vec<u8>, Vec<u8>> = e
            .begin_with(nucleus_txn::TxnOptions {
                at: Some(snapshot),
                read_only: true,
                ..Default::default()
            })
            .unwrap()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        // More commits, checkpoints dropping what they can, then the
        // large one commits.
        let mut after = Vec::new();
        for n in 30..60 {
            if let Some(c) = transaction(&e, &rng, n) {
                after.push(c);
            }
            if n % 10 == 0 {
                e.checkpoint().unwrap();
            }
        }
        for i in 150..200 {
            let k = format!("big{i:04}").into_bytes();
            let v = format!("b{i}").into_bytes();
            big.put(&k, &v).unwrap();
            big_writes.insert(k, Some(v));
        }
        let ts = big.commit().unwrap();
        after.push((ts, big_writes));
        e.checkpoint().unwrap();
        let mut reader = read_from(&e, from, snapshot, seed);
        let read = drain(&mut reader);
        assert_eq!(commits(&read), after, "seed {seed}");
        // The snapshot and the commits after it make the database now.
        let mut replica = copied;
        for (_, writes) in commits(&read) {
            for (k, v) in writes {
                match v {
                    Some(v) => replica.insert(k, v),
                    None => replica.remove(&k),
                };
            }
        }
        let now: BTreeMap<Vec<u8>, Vec<u8>> = e
            .begin()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(replica, now, "seed {seed}");
        let _ = expected;
    }
}

/// A reader that stops after any commit and starts again from that
/// commit's restart point — with the primary restarted between — reads
/// the same commits as one that never stopped.
#[test]
fn a_reader_starting_again_from_its_restart_point_loses_nothing() {
    for seed in 1..=8 {
        let p = Arc::new(SimPlatform::new(seed));
        let rng = SplitMix64::new(seed);
        let mut e = open(&p);
        let (s, l) = e.replication_start(1).unwrap();
        let mut expected = Vec::new();
        let mut reader = read_from(&e, l, s, seed);
        let mut read: Vec<Read> = Vec::new();
        // A large transaction spilling across the reader's stops (not
        // across the primary's restarts, which end it).
        let mut big: Option<(nucleus_txn::Transaction, Writes)> = None;
        let mut bigs = 0;
        let mut stops_mid_spill = 0;
        for n in 0..150 {
            if let Some(c) = transaction(&e, &rng, n) {
                expected.push(c);
            }
            if big.is_none() && rng.below(15) == 0 {
                big = Some((e.begin(), Writes::new()));
            }
            if let Some((t, w)) = &mut big {
                // Keys of its own each round: what it wrote before a stop
                // is only in intents logged before it.
                for i in 0..80 {
                    let k = format!("big{bigs}.{n:03}.{i:03}").into_bytes();
                    let v = format!("b{n}").into_bytes();
                    t.put(&k, &v).unwrap();
                    w.insert(k, Some(v));
                }
                if rng.below(6) == 0 {
                    let (t, w) = big.take().unwrap();
                    expected.push((t.commit().unwrap(), w));
                    bigs += 1;
                }
            }
            if n % 7 == 0 {
                e.checkpoint().unwrap();
            }
            if rng.below(10) == 0 {
                // Stop after some commit read, hold from its restart, and
                // maybe restart the primary too.
                if big.is_some() && e.intent_count().unwrap() > 0 {
                    stops_mid_spill += 1;
                }
                read.extend(drain(&mut reader));
                let (ts, restart) = read.last().map_or((s, l), |r| (r.commit.ts, r.restart));
                e.hold_log(1, Some(restart));
                if rng.below(3) == 0 && big.is_none() {
                    drop(reader);
                    drop(e);
                    e = open(&p);
                    // The slot given again.
                    e.hold_log(1, Some(restart));
                    e.hold_log(nucleus_txn::RESTORED_SLOT, None);
                }
                reader = read_from(&e, restart, ts, seed);
            }
        }
        if let Some((t, w)) = big.take() {
            expected.push((t.commit().unwrap(), w));
        }
        read.extend(drain(&mut reader));
        assert_eq!(commits(&read), expected, "seed {seed}");
        assert!(bigs > 0, "seed {seed}: a large transaction across stops");
        assert!(stops_mid_spill > 0, "seed {seed}: a stop while one spilled");
    }
}

/// A large transaction cut short by a crash leaves intents no commit
/// claims and only a vacuum deletes: the reader drops them once past where
/// it no longer ran, and holds the log from them no longer — while one
/// that began to spill after it looked keeps its own.
#[test]
fn a_transaction_cut_short_by_a_crash_is_held_no_longer() {
    let big = |e: &Engine, name: &str, writes: &mut Writes| {
        let mut t = e.begin();
        for i in 0..100 {
            let k = format!("{name}{i:03}").into_bytes();
            t.put(&k, b"x").unwrap();
            writes.insert(k, Some(b"x".to_vec()));
        }
        t
    };
    let small = |e: &Engine, n: usize| {
        let k = format!("k{n}").into_bytes();
        let mut c = e.begin();
        c.put(&k, b"v").unwrap();
        (
            c.commit().unwrap(),
            Writes::from([(k, Some(b"v".to_vec()))]),
        )
    };
    for seed in 1..=4 {
        let p = Arc::new(SimPlatform::new(seed));
        let rng = SplitMix64::new(seed);
        let e = open(&p);
        let (s, l) = e.replication_start(1).unwrap();
        let mut reader = read_from(&e, l, s, seed);
        let mut expected = Vec::new();
        let mut read = Vec::new();
        std::mem::forget(big(&e, "lost", &mut Writes::new()));
        // Commits after it make its intents durable.
        for n in 0..5 {
            expected.push(small(&e, n));
        }
        read.extend(drain(&mut reader));
        assert!(reader.decoder().pending().count() > 0, "held while it runs");
        let last = read.last().unwrap();
        let (restart, ts) = (last.restart, last.commit.ts);
        assert!(restart < last.end, "read again from its intents");
        drop(reader);
        drop(e);
        p.sim_fs().crash();
        let e = open(&p);
        e.hold_log(1, Some(restart));
        e.hold_log(nucleus_txn::RESTORED_SLOT, None);
        let mut reader = read_from(&e, restart, ts, seed);
        // One spills (its intents not yet durable) as the reader reads the
        // lost one's: it looks while the log runs past where it is ...
        let (mut a_writes, mut b_writes) = (Writes::new(), Writes::new());
        let a = big(&e, "a", &mut a_writes);
        read.extend(drain(&mut reader));
        // ... and another begins to spill after that: read in the same
        // pass as where it looked, it is no ended one's.
        let b = big(&e, "b", &mut b_writes);
        expected.push(small(&e, 100));
        read.extend(drain(&mut reader));
        expected.push((b.commit().unwrap(), b_writes));
        expected.push((a.commit().unwrap(), a_writes));
        // No vacuum: only the reader lets the lost one go.
        for n in 0..40 {
            if let Some(c) = transaction(&e, &rng, n) {
                expected.push(c);
            }
            if n % 10 == 0 {
                e.checkpoint().unwrap();
            }
            read.extend(drain(&mut reader));
            e.hold_log(1, Some(reader.restart()));
        }
        read.extend(drain(&mut reader));
        assert_eq!(reader.decoder().pending().count(), 0, "seed {seed}");
        assert_eq!(reader.restart(), reader.at(), "seed {seed}");
        e.checkpoint().unwrap();
        assert!(e.log_start() > restart, "seed {seed}: the log let go");
        // The vacuum's deletes of them later: nothing.
        e.vacuum().unwrap();
        expected.push(small(&e, 200));
        read.extend(drain(&mut reader));
        assert_eq!(commits(&read), expected, "seed {seed}");
        assert_eq!(reader.decoder().pending().count(), 0, "seed {seed}");
    }
}

/// A replica (§M17.5 R2): seeded from a snapshot while a large
/// transaction spills, then fed the commits after it, each applied at the
/// primary's timestamp and time — every snapshot there the primary's,
/// `AS OF` any of them, and no other writer there.
#[test]
fn a_replica_applies_each_commit_at_the_primarys_timestamp() {
    let keep = || EngineOptions {
        history: 1 << 20,
        history_time: u64::MAX / 2,
        ..opts()
    };
    let scan = |e: &Engine, at: Timestamp| -> BTreeMap<Vec<u8>, Vec<u8>> {
        e.begin_with(nucleus_txn::TxnOptions {
            at: Some(at),
            read_only: true,
            ..Default::default()
        })
        .unwrap()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    for seed in 1..=6 {
        let p = Arc::new(SimPlatform::new(seed));
        let rng = SplitMix64::new(seed);
        let primary =
            Engine::open(Arc::clone(&p) as Arc<dyn Platform>, Path::new("/p"), keep()).unwrap();
        // Its clock its own, a day ahead: its times are the primary's.
        let rp = Arc::new(SimPlatform::new(seed + 100));
        rp.sim_clock().advance(Duration::from_secs(86_400));
        let replica = Engine::open(
            Arc::clone(&rp) as Arc<dyn Platform>,
            Path::new("/r"),
            keep(),
        )
        .unwrap();
        replica.set_replica(true);
        for n in 0..20 {
            transaction(&primary, &rng, n);
        }
        let mut big = primary.begin();
        for i in 0..100 {
            big.put(format!("big{i:03}").as_bytes(), b"b").unwrap();
        }
        let (s, l) = primary.replication_start(1).unwrap();
        // The seed: the snapshot, one commit at its timestamp.
        let mut seed_txn = replica.begin_replicated();
        for (k, v) in scan(&primary, s) {
            seed_txn.put(&k, &v).unwrap();
        }
        seed_txn
            .commit_replicated(s, primary.commit_time(s).unwrap())
            .unwrap();
        let mut reader = read_from(&primary, l, s, seed);
        let mut applied = vec![s];
        for n in 20..80 {
            transaction(&primary, &rng, n);
            if n == 50 {
                big.commit().unwrap();
                big = primary.begin();
            }
            if rng.below(4) == 0 {
                for r in drain(&mut reader) {
                    let mut t = replica.begin_replicated();
                    for (k, v) in &r.commit.writes {
                        match v {
                            Some(v) => t.put(k, v).unwrap(),
                            None => t.delete(k).unwrap(),
                        }
                    }
                    assert_eq!(
                        t.commit_replicated(r.commit.ts, r.commit.time).unwrap(),
                        r.commit.ts
                    );
                    applied.push(r.commit.ts);
                    primary.hold_log(1, Some(r.restart));
                }
            }
            if rng.below(10) == 0 {
                replica.vacuum().unwrap();
                replica.checkpoint().unwrap();
            }
        }
        drop(big);
        assert!(applied.len() > 20, "seed {seed}");
        assert_eq!(replica.visible(), *applied.last().unwrap(), "seed {seed}");
        for &ts in &applied {
            assert_eq!(
                scan(&replica, ts),
                scan(&primary, ts),
                "seed {seed} at {ts:?}"
            );
            assert_eq!(
                replica.commit_time(ts).unwrap(),
                primary.commit_time(ts).unwrap(),
                "seed {seed} at {ts:?}"
            );
        }
        // No other writer on a replica; the applier only after the last.
        let mut t = replica.begin();
        assert!(matches!(
            t.put(b"x", b"y"),
            Err(nucleus_txn::Error::ReadOnly)
        ));
        let mut t = replica.begin_replicated();
        t.put(b"x", b"y").unwrap();
        assert!(t.commit_replicated(s, None).is_err(), "seed {seed}");
        // Promoted, it writes.
        replica.set_replica(false);
        let mut t = replica.begin();
        t.put(b"x", b"y").unwrap();
        assert!(t.commit().unwrap() > *applied.last().unwrap());
    }
}

/// Synchronous replication (§M17.5 R3): a commit is visible, and
/// returns, once the replicas have it — not before, to no reader; a
/// replica being seeded meanwhile gets it; a reader told of it (its
/// token) waits for it.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_synchronous_commit_is_seen_once_its_replicas_have_it() {
    let deadline = || std::time::Instant::now() + Duration::from_secs(10);
    let p = Arc::new(SimPlatform::new(7));
    let e = open(&p);
    let mut t = e.begin();
    t.put(b"a", b"1").unwrap();
    let first = t.commit().unwrap();
    e.require_replicas(true);
    let writer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut t = e.begin();
            t.put(b"b", b"2").unwrap();
            t.commit().unwrap()
        })
    };
    let until = deadline();
    while e.last_commit() <= first {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    let ts = e.last_commit();
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !writer.is_finished(),
        "a synchronous commit returned unreplicated"
    );
    assert!(e.visible() < ts);
    assert_eq!(e.begin().get(b"b").unwrap(), None);
    assert!(!e.wait_visible(ts, Duration::from_millis(20)));
    // A retry after losing to it waits for it a while, not for good.
    let at = std::time::Instant::now();
    e.settle().unwrap();
    assert!(at.elapsed() < Duration::from_secs(5));
    // A replica seeded now: its snapshot has the commit (no waiting for
    // itself).
    let (s, _) = e.replication_start(1).unwrap();
    assert_eq!(s, ts);
    assert_eq!(
        e.begin_seed(s).unwrap().get(b"b").unwrap(),
        Some(b"2".to_vec())
    );
    assert!(e.begin_seed(Timestamp::from(u64::from(ts) + 1)).is_err());
    let waiter = {
        let e = e.clone();
        std::thread::spawn(move || e.wait_visible(ts, Duration::from_secs(10)))
    };
    // Replicated up to the one before: still waiting.
    e.set_replicated(first);
    std::thread::sleep(Duration::from_millis(30));
    assert!(!writer.is_finished() && !waiter.is_finished());
    e.set_replicated(ts);
    assert_eq!(writer.join().unwrap(), ts);
    assert!(waiter.join().unwrap());
    assert_eq!(e.begin().get(b"b").unwrap(), Some(b"2".to_vec()));
    // One not waiting: back at once, seen once replicated.
    let local = |key: &[u8]| {
        let mut t = e.begin_local();
        t.put(key, b"5").unwrap();
        let l = t.commit().unwrap();
        assert!(e.visible() < l);
        assert_eq!(e.begin().get(key).unwrap(), None);
        l
    };
    let l = local(b"l1");
    // Another after it reads it, unseen, and commits without a conflict
    // (the audit chain's next record).
    let mut t = e.begin_local();
    assert_eq!(t.get(b"l1").unwrap(), Some(b"5".to_vec()));
    t.put(b"l1", b"6").unwrap();
    let l2 = t.commit().unwrap();
    assert!(l2 > l && e.visible() < l);
    e.set_replicated(l);
    assert!(e.visible() >= l && e.visible() < l2);
    e.set_replicated(l2);
    assert_eq!(e.begin().get(b"l1").unwrap(), Some(b"6".to_vec()));
    // Turned off, a commit waits for no one; turning it off lets the
    // waiting ones go, and shows the ones that did not wait.
    let l = local(b"l2");
    e.require_replicas(false);
    assert!(e.visible() >= l);
    let mut t = e.begin();
    t.put(b"c", b"3").unwrap();
    let c = t.commit().unwrap();
    assert!(e.visible() >= c);
    e.require_replicas(true);
    let writer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut t = e.begin();
            t.put(b"d", b"4").unwrap();
            t.commit().unwrap()
        })
    };
    let until = deadline();
    while e.last_commit() <= c {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert!(!writer.is_finished());
    e.require_replicas(false);
    let d = writer.join().unwrap();
    assert!(e.visible() >= d);
}

/// A server that takes no writes (a replica, a primary whose lease ran
/// out or that stepped down) commits none of its own either — no audit
/// record a replica still following it would take past where a new
/// primary's history forks (gh #57); begun before, it fails at its commit.
#[test]
fn a_server_taking_no_writes_commits_nothing_of_its_own() {
    let p = Arc::new(SimPlatform::new(11));
    let e = open(&p);
    let mut early = e.begin_local();
    early.put(b"a", b"1").unwrap();
    e.set_replica(true);
    assert!(matches!(early.commit(), Err(nucleus_txn::Error::ReadOnly)));
    // Begun since, it takes no write at all.
    let mut t = e.begin_local();
    assert!(matches!(
        t.put(b"b", b"2"),
        Err(nucleus_txn::Error::ReadOnly)
    ));
    e.set_replica(false);
    let mut t = e.begin_local();
    t.put(b"c", b"3").unwrap();
    t.commit().unwrap();
    let r = e.begin();
    assert_eq!(r.get(b"a").unwrap(), None);
    assert_eq!(r.get(b"b").unwrap(), None);
    assert_eq!(r.get(b"c").unwrap(), Some(b"3".to_vec()));
}

/// A primary that stops taking writes (a replica now: its lease lost,
/// stepped down) lets go of its commits waiting for the replicas (§M17.5
/// R4, issue #29): each fails as of unknown outcome and stays unseen
/// here; taking writes again, a later commit, once replicated, shows it.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn commits_waiting_for_replicas_are_let_go_unseen() {
    let p = Arc::new(SimPlatform::new(11));
    let e = open(&p);
    let mut t = e.begin();
    t.put(b"a", b"1").unwrap();
    let first = t.commit().unwrap();
    e.require_replicas(true);
    let writer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut t = e.begin();
            t.put(b"b", b"2").unwrap();
            t.commit()
        })
    };
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while e.last_commit() <= first {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    let b = e.last_commit();
    std::thread::sleep(Duration::from_millis(30));
    assert!(!writer.is_finished());
    e.set_replica(true);
    assert!(matches!(
        writer.join().unwrap(),
        Err(nucleus_txn::Error::OutcomeUnknown)
    ));
    assert!(e.visible() < b);
    assert_eq!(e.begin().get(b"b").unwrap(), None);
    // A commit after it waits as before; replicated, both are seen.
    e.set_replica(false);
    let writer = {
        let e = e.clone();
        std::thread::spawn(move || {
            let mut t = e.begin();
            t.put(b"c", b"3").unwrap();
            t.commit()
        })
    };
    while e.last_commit() <= b {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert!(!writer.is_finished(), "a later commit was let go too");
    e.set_replicated(e.last_commit());
    let c = writer.join().unwrap().unwrap();
    assert!(e.visible() >= c);
    assert_eq!(e.begin().get(b"b").unwrap(), Some(b"2".to_vec()));
}
