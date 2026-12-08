// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What the router costs on one node (PLAN.md §M18 S5): point reads (one
//! thread and eight, a hundred to a transaction and one — a statement's
//! read), single-key commits and full scans through the
//! local KV, the ranged KV over one range, and over a thousand — 15
//! rounds interleaved, medians and the least of each (the least steadier
//! on a busy machine).  Not run by default:
//!
//!     cargo test --release -p nucleus-range --test cost -- --ignored --nocapture

use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_platform::{Rng, SplitMix64};
use nucleus_range::{LoadRules, Ranged, Sizes};

const KEYS: u64 = 1_000_000;

fn key(n: u64) -> Vec<u8> {
    format!("user{n:012}").into_bytes()
}

fn loaded() -> Arc<dyn Kv> {
    let db: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
    for batch in 0..KEYS / 10_000 {
        let mut t = db.begin(TxnOptions::default()).unwrap();
        for i in batch * 10_000..(batch + 1) * 10_000 {
            t.put(&key(i), &[7u8; 100]).unwrap();
        }
        t.commit().unwrap();
    }
    db
}

fn reads(kv: &dyn Kv, n: u64, seed: u64) {
    reads_by(kv, n, 100, seed);
}

/// `n` point reads, `per` to a transaction.
fn reads_by(kv: &dyn Kv, n: u64, per: u64, seed: u64) {
    let rng = SplitMix64::new(seed);
    for _ in 0..n / per {
        let t = kv.begin(TxnOptions::read_only()).unwrap();
        for _ in 0..per {
            assert!(t.get(&key(rng.below(KEYS))).unwrap().is_some());
        }
    }
}

fn reads_threads(kv: &Arc<dyn Kv>, n: u64) {
    reads_threads_by(kv, n, 100);
}

fn reads_threads_by(kv: &Arc<dyn Kv>, n: u64, per: u64) {
    std::thread::scope(|s| {
        for w in 0..8 {
            let kv = Arc::clone(kv);
            s.spawn(move || reads_by(kv.as_ref(), n / 8, per, w + 1));
        }
    });
}

fn writes(kv: &dyn Kv, n: u64, seed: u64) {
    let rng = SplitMix64::new(seed);
    for _ in 0..n {
        let mut t = kv.begin(TxnOptions::default()).unwrap();
        t.put(&key(rng.below(KEYS)), &[8u8; 100]).unwrap();
        t.commit().unwrap();
    }
}

fn scan(kv: &dyn Kv) {
    let t = kv.begin(TxnOptions::read_only()).unwrap();
    let n = t.scan(Bound::Unbounded, Bound::Unbounded).unwrap().count() as u64;
    assert!(n >= KEYS);
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// Point reads on eight threads while another splits and merges a range
/// every `every` (each change makes every transaction's view stale: its
/// next request asks the range's server and takes the view afresh).
#[test]
#[ignore = "a measurement: run by hand"]
fn reads_while_ranges_change() {
    let base = loaded();
    let r = Arc::new(Ranged::new(Arc::clone(&base)).unwrap());
    for i in 1..100 {
        r.store().split(&key(i * KEYS / 100), false).unwrap();
    }
    let kv: Arc<dyn Kv> = Arc::clone(&r) as Arc<dyn Kv>;
    for every in [
        None,
        Some(Duration::from_millis(10)),
        Some(Duration::from_millis(1)),
    ] {
        let mut times = Vec::new();
        let mut changes = 0;
        for round in 0..9u64 {
            let stop = std::sync::atomic::AtomicBool::new(false);
            let t = Instant::now();
            let made = std::thread::scope(|sc| {
                let changer = sc.spawn(|| {
                    let rng = SplitMix64::new(round);
                    let mut n = 0u64;
                    while let Some(e) = every
                        && !stop.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let k = key(rng.below(KEYS));
                        if rng.below(2) == 0 {
                            r.store().split(&k, false).unwrap();
                        } else {
                            r.store().merge(&k, false).unwrap();
                        }
                        n += 1;
                        std::thread::sleep(e);
                    }
                    n
                });
                reads_threads(&kv, 800_000);
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                changer.join().unwrap()
            });
            times.push(t.elapsed());
            changes += made;
        }
        let secs: f64 = times.iter().map(Duration::as_secs_f64).sum();
        eprintln!(
            "8 threads' point reads, a change every {every:?}: median {:?}, {:.0} changes a second",
            median(times),
            changes as f64 / secs
        );
    }
}

/// The background check (sizes and load, the defaults) over 1000 ranges:
/// how long one pass takes, and point reads on eight threads while
/// passes run back to back.
#[test]
#[ignore = "a measurement: run by hand"]
fn the_checks_cost() {
    let base = loaded();
    let r = Arc::new(Ranged::new(base).unwrap());
    // Sticky: small, kept from merges — each still sized and its load
    // taken at every pass.
    for i in 1..1000 {
        r.store().split(&key(i * KEYS / 1000), true).unwrap();
    }
    let kv: Arc<dyn Kv> = Arc::clone(&r) as Arc<dyn Kv>;
    let mut passes = Vec::new();
    for _ in 0..9 {
        let t = Instant::now();
        let b = r
            .store()
            .balance(Sizes::DEFAULT, LoadRules::DEFAULT)
            .unwrap();
        passes.push(t.elapsed());
        assert!(!b.changed(), "{b:?}");
    }
    eprintln!("one pass over 1000 ranges: median {:?}", median(passes));
    for checking in [false, true, false, true] {
        let mut times = Vec::new();
        let mut made = 0u64;
        for _ in 0..9 {
            let stop = std::sync::atomic::AtomicBool::new(false);
            let t = Instant::now();
            made += std::thread::scope(|sc| {
                let checker = sc.spawn(|| {
                    let mut n = 0;
                    while checking && !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        r.store()
                            .balance(Sizes::DEFAULT, LoadRules::DEFAULT)
                            .unwrap();
                        n += 1;
                    }
                    n
                });
                reads_threads(&kv, 800_000);
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                checker.join().unwrap()
            });
            times.push(t.elapsed());
        }
        eprintln!(
            "8 threads' point reads, checks back to back {checking}: median {:?} ({made} passes)",
            median(times)
        );
    }
}

#[test]
#[ignore = "a measurement: run by hand"]
fn the_routers_cost() {
    let local = loaded();
    let one: Arc<dyn Kv> = Arc::new(Ranged::new(Arc::clone(&local)).unwrap());
    // A second database cut into a thousand ranges (each branch's ranges
    // are its own authority's: a separate store).
    let many_base = loaded();
    let many = Ranged::new(Arc::clone(&many_base)).unwrap();
    for i in 1..1000 {
        many.store().split(&key(i * KEYS / 1000), false).unwrap();
    }
    let many: Arc<dyn Kv> = Arc::new(many);
    let cases: [(&str, &dyn Fn(&Arc<dyn Kv>, u64)); 6] = [
        ("point reads, 1 thread (200k)", &|kv, r| {
            reads(kv.as_ref(), 200_000, r)
        }),
        ("point reads, 8 threads (800k)", &|kv, _| {
            reads_threads(kv, 800_000)
        }),
        (
            "point reads, 1 thread, one a transaction (50k)",
            &|kv, r| reads_by(kv.as_ref(), 50_000, 1, r),
        ),
        (
            "point reads, 8 threads, one a transaction (400k)",
            &|kv, _| reads_threads_by(kv, 400_000, 1),
        ),
        ("single-key commits (20k)", &|kv, r| {
            writes(kv.as_ref(), 20_000, r)
        }),
        ("full scans of 1M keys (x3)", &|kv, _| {
            for _ in 0..3 {
                scan(kv.as_ref());
            }
        }),
    ];
    for (name, f) in cases {
        let variants: [(&str, &Arc<dyn Kv>); 4] = [
            ("local", &local),
            ("ranged, 1 range", &one),
            ("local (2nd db)", &many_base),
            ("ranged, 1000 ranges", &many),
        ];
        let mut times = vec![Vec::new(); variants.len()];
        for round in 0..15u64 {
            for (i, (_, kv)) in variants.iter().enumerate() {
                let t = Instant::now();
                f(kv, round + 1);
                times[i].push(t.elapsed());
            }
        }
        let least: Vec<Duration> = times.iter().map(|t| *t.iter().min().unwrap()).collect();
        let m: Vec<Duration> = times.into_iter().map(median).collect();
        let pct = |a: Duration, b: Duration| (b.as_secs_f64() / a.as_secs_f64() - 1.0) * 100.0;
        eprintln!(
            "{name}: medians local {:?}, 1 range {:+.1} %, 1000 ranges {:+.1} %; \
             least local {:?}, 1 range {:+.1} %, 1000 ranges {:+.1} %",
            m[0],
            pct(m[0], m[1]),
            pct(m[2], m[3]),
            least[0],
            pct(least[0], least[1]),
            pct(least[2], least[3]),
        );
    }
}
