// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `Transaction::last_before` read again and again, each time below the
//! key it gave, is a scan backward (gh #44): whatever the transaction
//! writes and deletes, whatever others commit or hold as intents, it
//! gives what a scan gives, last first — or says it cannot tell (its
//! writes spilled, a committed side area unresolved), never something
//! else.

use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Platform, Rng, SplitMix64};
use nucleus_storage::StoreOptions;
use nucleus_txn::{Engine, EngineOptions, Transaction};

fn engine(txn_memory: usize) -> Engine {
    let p = Arc::new(SimPlatform::new(11));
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

fn key(i: u64) -> Vec<u8> {
    format!("k{i:04}").into_bytes()
}

fn bound(rng: &mut SplitMix64) -> Bound<Vec<u8>> {
    match rng.next_u64() % 5 {
        0 => Bound::Unbounded,
        1 | 2 => Bound::Included(key(rng.next_u64() % 400)),
        _ => Bound::Excluded(key(rng.next_u64() % 400)),
    }
}

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// `(start, end)` backward by `last_before`, at most `most` entries;
/// `None` where it cannot tell.
fn backward(
    t: &Transaction,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
    most: usize,
) -> Option<Entries> {
    let mut out = Vec::new();
    let mut end: Bound<Vec<u8>> = end.map(<[u8]>::to_vec);
    while out.len() < most {
        match t
            .last_before(start, end.as_ref().map(Vec::as_slice))
            .unwrap()?
        {
            None => break,
            Some((k, v)) => {
                end = Bound::Excluded(k.clone());
                out.push((k, v));
            }
        }
    }
    Some(out)
}

fn forward(t: &Transaction, start: Bound<&[u8]>, end: Bound<&[u8]>, most: usize) -> Entries {
    let mut all: Entries = t.scan(start, end).unwrap().map(Result::unwrap).collect();
    all.reverse();
    all.truncate(most);
    all
}

#[test]
fn last_before_again_and_again_is_a_scan_backward() {
    let e = engine(1 << 20);
    let mut rng = SplitMix64::new(44);
    let mut t = e.begin();
    for i in (0..400).step_by(3) {
        t.put(&key(i), b"old").unwrap();
    }
    t.commit().unwrap();
    let mut told = 0;
    for round in 0..40 {
        // Another transaction's intents, left uncommitted while this one
        // reads: never seen.
        let mut held = e.begin();
        for _ in 0..5 {
            let _ = held.put(&key(rng.next_u64() % 400), b"held");
        }
        let mut t = e.begin();
        for step in 0..300 {
            match rng.next_u64() % 10 {
                0..=2 => {
                    let _ = t.put(
                        &key(rng.next_u64() % 400),
                        format!("{round}.{step}").as_bytes(),
                    );
                }
                3 => {
                    let _ = t.delete(&key(rng.next_u64() % 400));
                }
                4 => {
                    // Committed after this one's snapshot: never seen.
                    let mut o = e.begin();
                    if o.put(&key(rng.next_u64() % 400), b"other").is_ok() {
                        let _ = o.commit();
                    }
                }
                _ => {
                    let (s, end) = (bound(&mut rng), bound(&mut rng));
                    let (s, end) = (
                        s.as_ref().map(Vec::as_slice),
                        end.as_ref().map(Vec::as_slice),
                    );
                    let most = 1 + (rng.next_u64() % 12) as usize;
                    if let Some(got) = backward(&t, s, end, most) {
                        told += 1;
                        assert_eq!(
                            got,
                            forward(&t, s, end, most),
                            "round {round} step {step}: {s:?} {end:?}"
                        );
                    }
                }
            }
        }
        drop(held);
        if round % 2 == 0 {
            let _ = t.commit();
        }
        // Deletions committed too, now and then.
        if round % 5 == 4 {
            let mut d = e.begin();
            for _ in 0..20 {
                let _ = d.delete(&key(rng.next_u64() % 400));
            }
            let _ = d.commit();
        }
    }
    assert!(told > 1000, "it told {told} times");
}

/// An older snapshot sees the versions before later commits, deletions
/// included.
#[test]
fn an_older_snapshot_reads_backward_what_it_saw() {
    let e = engine(1 << 20);
    let mut t = e.begin();
    for i in 0..50 {
        t.put(&key(i), b"v1").unwrap();
    }
    t.commit().unwrap();
    let old = e.begin();
    let mut t = e.begin();
    for i in (0..50).step_by(2) {
        t.delete(&key(i)).unwrap();
    }
    for i in 50..60 {
        t.put(&key(i), b"v2").unwrap();
    }
    t.commit().unwrap();
    let all = (Bound::Unbounded, Bound::Unbounded);
    assert_eq!(
        backward(&old, all.0, all.1, 100).unwrap(),
        forward(&old, all.0, all.1, 100)
    );
    assert_eq!(
        backward(&old, all.0, all.1, 1).unwrap(),
        vec![(key(49), b"v1".to_vec())]
    );
    let now = e.begin();
    assert_eq!(
        backward(&now, all.0, all.1, 100).unwrap(),
        forward(&now, all.0, all.1, 100)
    );
    assert_eq!(
        backward(&now, all.0, all.1, 1).unwrap(),
        vec![(key(59), b"v2".to_vec())]
    );
}

/// Writes spilled past the transaction's memory: it cannot tell (its keys
/// may be in its side area alone), and says so.
#[test]
fn spilled_writes_make_it_decline() {
    let e = engine(4096);
    let mut t = e.begin();
    for i in 0..400 {
        t.put(&key(i), b"filler filler filler").unwrap();
    }
    assert_eq!(
        t.last_before(Bound::Unbounded, Bound::Unbounded).unwrap(),
        None
    );
}
