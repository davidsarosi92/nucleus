// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `Transaction::scan_few` reads a short range at once (gh #20): whatever
//! the transaction writes and deletes, whatever others commit or hold as
//! intents, whichever snapshot reads, it gives what a scan gives — or says
//! it cannot (more than it may give, the range past its leaf, the
//! transaction's own writes in it), never something else.

use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::StoreOptions;
use nucleus_txn::{Engine, EngineOptions, Transaction};

fn engine() -> Engine {
    engine_with(1 << 20)
}

fn engine_with(txn_memory: usize) -> Engine {
    let p = Arc::new(SimPlatform::new(20));
    let opts = EngineOptions {
        store: StoreOptions {
            cache_pages: 64,
            wal_segment_size: 1 << 16,
            ..Default::default()
        },
        checkpoint_wal_bytes: 1 << 20,
        history: 0,
        history_time: 0,
        txn_memory,
        wal_minimal: true,
        replication: false,
    };
    Engine::open(p as Arc<dyn Platform>, Path::new("/db"), opts).unwrap()
}

/// Keys with zero bytes in them too: escaped in the store.
fn key(i: u64) -> Vec<u8> {
    let mut k = b"t\x00\x01".to_vec();
    k.extend_from_slice(&(i / 3).to_be_bytes());
    k.push((i % 3) as u8);
    k
}

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

fn scanned(t: &Transaction, start: &[u8], end: &[u8]) -> Entries {
    t.scan(Bound::Included(start), Bound::Excluded(end))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Checks a random short range of `t`; whether `scan_few` gave it.
fn check(t: &Transaction, rng: &mut SplitMix64, what: &str) -> bool {
    let a = rng.next_u64() % 600;
    let (start, end) = (key(a), key(a + rng.next_u64() % 8));
    let max = 1 + (rng.next_u64() % 6) as usize;
    let mut got = vec![(b"stale".to_vec(), Vec::new())];
    if t.scan_few(&start, &end, max, &mut got).unwrap() {
        let want = scanned(t, &start, &end);
        assert!(want.len() <= max, "{what}: gave {got:?}, more than {max}");
        assert_eq!(got, want, "{what}: {start:?}..{end:?}");
        true
    } else {
        // The range's first entries; the rest past the last, scanned.
        let mut all = got.clone();
        let from = match got.last() {
            Some((k, _)) => Bound::Excluded(k.as_slice()),
            None => Bound::Included(start.as_slice()),
        };
        all.extend(
            t.scan(from, Bound::Excluded(&end))
                .unwrap()
                .map(Result::unwrap),
        );
        assert!(got.len() <= max, "{what}: gave {got:?}, more than {max}");
        assert_eq!(
            all,
            scanned(t, &start, &end),
            "{what}: {start:?}..{end:?}, gave {got:?}"
        );
        false
    }
}

#[test]
fn a_few_read_at_once_are_what_a_scan_reads() {
    let e = engine();
    let mut rng = SplitMix64::new(20);
    let mut t = e.begin();
    for i in (0..600).step_by(2) {
        t.put(&key(i), format!("v{i}").as_bytes()).unwrap();
    }
    t.commit().unwrap();
    let (mut told, mut declined) = (0, 0);
    for round in 0..40u32 {
        // Another transaction's intents, left uncommitted: never seen.
        let mut held = e.begin();
        for _ in 0..5 {
            let _ = held.put(&key(rng.next_u64() % 600), b"held");
        }
        // An older snapshot, reading while later commits come.
        let old = e.begin();
        let mut t = e.begin();
        for step in 0..300 {
            match rng.next_u64() % 10 {
                0 | 1 => {
                    let _ = t.put(
                        &key(rng.next_u64() % 600),
                        format!("{round}.{step}").as_bytes(),
                    );
                }
                2 => {
                    let _ = t.delete(&key(rng.next_u64() % 600));
                }
                3 => {
                    let mut o = e.begin();
                    let k = key(rng.next_u64() % 600);
                    let r = if rng.next_u64().is_multiple_of(3) {
                        o.delete(&k)
                    } else {
                        o.put(&k, b"other")
                    };
                    if r.is_ok() {
                        let _ = o.commit();
                    }
                }
                4 | 5 => {
                    if check(&old, &mut rng, &format!("old, round {round} step {step}")) {
                        told += 1;
                    } else {
                        declined += 1;
                    }
                }
                _ => {
                    if check(&t, &mut rng, &format!("round {round} step {step}")) {
                        told += 1;
                    } else {
                        declined += 1;
                    }
                }
            }
        }
        drop(held);
        drop(old);
        if round.is_multiple_of(2) {
            let _ = t.commit();
        }
    }
    assert!(told > 2000, "it told {told} times, declined {declined}");
    assert!(declined > 100, "it declined {declined} times, told {told}");
}

/// A range over more entries than asked for, or with a value kept out of
/// its cell, is given in part (its first entries), the rest left to a
/// scan; an empty one is told.
#[test]
fn it_declines_what_it_cannot_read_at_once() {
    let e = engine();
    let mut t = e.begin();
    for i in 0..20 {
        t.put(&key(i), b"v").unwrap();
    }
    t.put(&key(30), &vec![7u8; 64 << 10]).unwrap();
    t.commit().unwrap();
    let r = e.begin();
    let mut got = Vec::new();
    assert!(r.scan_few(&key(0), &key(4), 4, &mut got).unwrap());
    assert_eq!(got.len(), 4);
    assert!(!r.scan_few(&key(0), &key(5), 4, &mut got).unwrap());
    assert_eq!(got, scanned(&r, &key(0), &key(4)));
    assert!(!r.scan_few(&key(29), &key(31), 4, &mut got).unwrap());
    assert!(got.is_empty());
    assert!(r.scan_few(&key(21), &key(29), 4, &mut got).unwrap());
    assert!(got.is_empty());
    // Its own write in the range: scanned.
    let mut w = e.begin();
    w.put(&key(2), b"mine").unwrap();
    assert!(!w.scan_few(&key(0), &key(4), 8, &mut got).unwrap());
    assert!(got.is_empty());
    assert!(w.scan_few(&key(4), &key(8), 8, &mut got).unwrap());
    assert_eq!(got, scanned(&w, &key(4), &key(8)));
}

/// Another transaction's writes spilled into the store — its intents
/// while it runs, then committed and not yet resolved: never seen before
/// its commit, seen (or left to a scan) after.
#[test]
fn spilled_writes_of_others_are_read_as_a_scan_reads() {
    let e = engine_with(4096);
    // Loaded in small transactions: none spilled.
    for from in (0..600).step_by(20) {
        let mut t = e.begin();
        for i in (from..from + 20).step_by(2) {
            t.put(&key(i), b"old").unwrap();
        }
        t.commit().unwrap();
    }
    let mut rng = SplitMix64::new(21);
    let before = e.begin();
    let mut big = e.begin();
    for i in 0..600 {
        big.put(&key(i), b"filler filler filler filler").unwrap();
    }
    let during = e.begin();
    let mut told = 0;
    for step in 0..400 {
        told += check(&before, &mut rng, &format!("before, step {step}")) as usize;
        told += check(&during, &mut rng, &format!("during, step {step}")) as usize;
    }
    big.commit().unwrap();
    let after = e.begin();
    for step in 0..400 {
        told += check(
            &before,
            &mut rng,
            &format!("before, after its commit, step {step}"),
        ) as usize;
        check(&after, &mut rng, &format!("after, step {step}"));
    }
    assert!(told > 400, "it told {told} times");
}
