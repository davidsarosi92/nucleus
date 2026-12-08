// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Load splits (PLAN.md §M18 S4): a hot range split where its sampled
//! requests are, in `k` parts at once — measured against halving — and
//! not where a split would not spread the load (one direction, requests
//! crossing every cut, one key); a load split's parts kept from merges a
//! while.  The check's clock is the test's: each "second" a known number
//! of requests.

use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_platform::{Rng, SplitMix64};
use nucleus_range::{Balanced, LoadRules, Ranged, Sizes};

const KEYS: u64 = 10_000;

fn key(n: u64) -> Vec<u8> {
    format!("k{n:05}").into_bytes()
}

fn loaded() -> Ranged {
    let db: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
    let r = Ranged::new(db).unwrap();
    let mut t = r.begin(TxnOptions::default()).unwrap();
    for i in 0..KEYS {
        t.put(&key(i), b"v").unwrap();
    }
    t.commit().unwrap();
    r
}

/// No splits or merges by size.
const NO_SIZES: Sizes = Sizes {
    split: u64::MAX,
    merge: 0,
    merged: 0,
};

/// A second's reads: `n` keys drawn by `pick`.
fn second(r: &Ranged, n: u64, pick: &mut dyn FnMut() -> u64) {
    let t = r.begin(TxnOptions::read_only()).unwrap();
    for _ in 0..n {
        t.get(&key(pick())).unwrap();
    }
}

/// Seconds of load and a check after each until two checks in a row
/// change nothing and no range serves past the threshold: how many it
/// took to the first of them.
fn settle(r: &Ranged, rules: LoadRules, n: u64, pick: &mut dyn FnMut() -> u64) -> (u32, Balanced) {
    let s = r.store();
    let t0 = Instant::now();
    let mut all = Balanced::default();
    let mut quiet = 0;
    for sec in 1..=60u32 {
        second(r, n, pick);
        let b = s
            .balance_at(NO_SIZES, rules, t0 + Duration::from_secs(u64::from(sec)))
            .unwrap();
        s.check().unwrap();
        all += b;
        let hottest = s
            .ranges()
            .iter()
            .map(|d| s.load(d.id).unwrap())
            .fold(0.0, f64::max);
        if sec > 1 && !b.changed() && hottest <= rules.per_second {
            quiet += 1;
            if quiet == 2 {
                return (sec - 1, all);
            }
        } else {
            quiet = 0;
        }
    }
    panic!("never settles: {all:?}");
}

/// 80 % of the reads on a tenth of the keys, the rest anywhere.
fn skewed(seed: u64) -> impl FnMut() -> u64 {
    let rng = SplitMix64::new(seed);
    move || {
        if rng.below(10) < 8 {
            2000 + rng.below(1000)
        } else {
            rng.below(KEYS)
        }
    }
}

fn rules(parts: usize) -> LoadRules {
    LoadRules {
        per_second: 1000.0,
        parts,
        hold: Duration::from_secs(300),
    }
}

/// A range eight times past the threshold, its load on a tenth of its
/// keys: split there, until no range is hot; `k` parts at once settle in
/// fewer checks than halving round after round.
#[test]
fn a_hot_range_splits_where_its_load_is() {
    for times in [8, 32] {
        hot_range_split(times);
    }
}

/// [`a_hot_range_splits_where_its_load_is`] at `times` the threshold.
fn hot_range_split(times: u64) {
    let mut k_way = Vec::new();
    let mut halving = Vec::new();
    for seed in 1..=5 {
        for (parts, out) in [(8, &mut k_way), (2, &mut halving)] {
            let r = loaded();
            let (secs, b) = settle(&r, rules(parts), times * 1000, &mut skewed(seed));
            let s = r.store();
            // The cuts fall where the load is: most inside the hot tenth.
            let inside = s
                .ranges()
                .iter()
                .skip(1)
                .filter(|d| d.start >= key(2000) && d.start <= key(3000))
                .count();
            assert!(
                inside * 2 >= s.ranges().len() - 1,
                "{parts} parts: {inside} of {} cuts in the hot keys",
                s.ranges().len() - 1
            );
            assert_eq!(b.load_splits, b.splits);
            out.push((secs, s.ranges().len()));
        }
    }
    let mean = |v: &[(u32, usize)]| {
        (
            v.iter().map(|x| f64::from(x.0)).sum::<f64>() / v.len() as f64,
            v.iter().map(|x| x.1 as f64).sum::<f64>() / v.len() as f64,
        )
    };
    let (k_secs, k_ranges) = mean(&k_way);
    let (h_secs, h_ranges) = mean(&halving);
    eprintln!(
        "load splits at {times}x: k parts {k_secs:.1} checks, {k_ranges:.1} ranges; \
         halving {h_secs:.1} checks, {h_ranges:.1} ranges"
    );
    assert!(k_secs < h_secs, "k parts {k_way:?}, halving {halving:?}");
}

/// A sequential insert runs hot at its end alone: a split would move the
/// load along, so none is made.
#[test]
fn a_sequential_insert_is_not_split_by_load() {
    let r = loaded();
    let s = r.store();
    let t0 = Instant::now();
    let mut next = KEYS;
    let mut all = Balanced::default();
    for sec in 1..=6u64 {
        let mut t = r.begin(TxnOptions::default()).unwrap();
        for _ in 0..3000 {
            t.put(&key(next), b"v").unwrap();
            next += 1;
        }
        t.commit().unwrap();
        all += s
            .balance_at(NO_SIZES, rules(8), t0 + Duration::from_secs(sec))
            .unwrap();
    }
    assert_eq!(all.splits, 0, "{all:?}");
    assert!(
        all.refused > 0 && all.refusal == Some("one direction"),
        "{all:?}"
    );
}

/// Scans of the whole range cross every cut: no split spreads them.
#[test]
fn scans_crossing_every_cut_are_not_split_by_load() {
    let r = loaded();
    let s = r.store();
    let t0 = Instant::now();
    let mut all = Balanced::default();
    for sec in 1..=6u64 {
        let t = r.begin(TxnOptions::read_only()).unwrap();
        let rng = SplitMix64::new(sec);
        for _ in 0..200u64 {
            // From a key near the start to the end, in no order.
            let i = rng.below(200);
            let from = key(i);
            let n = t
                .scan(Bound::Included(&from), Bound::Excluded(b"l"))
                .unwrap()
                .count();
            assert_eq!(n as u64, KEYS - i);
        }
        all += s
            .balance_at(
                NO_SIZES,
                LoadRules {
                    per_second: 50.0,
                    ..rules(8)
                },
                t0 + Duration::from_secs(sec),
            )
            .unwrap();
    }
    assert_eq!(all.splits, 0, "{all:?}");
    assert_eq!(all.refusal, Some("the requests cross every cut"), "{all:?}");
}

/// One key holding nearly all the load: a split would leave it as hot.
/// (Near 90 % a sample of 128 may show it under: then the split isolates
/// it from the rest, as Spanner isolates a hot row — so 99 % here.)
#[test]
fn one_hot_key_is_not_split_by_load() {
    let r = loaded();
    let rng = SplitMix64::new(4);
    let mut pick = move || {
        if rng.below(100) < 99 {
            4242
        } else {
            rng.below(KEYS)
        }
    };
    let s = r.store();
    let t0 = Instant::now();
    let mut all = Balanced::default();
    for sec in 1..=6u64 {
        second(&r, 5000, &mut pick);
        all += s
            .balance_at(NO_SIZES, rules(8), t0 + Duration::from_secs(sec))
            .unwrap();
    }
    assert_eq!(all.splits, 0, "{all:?}");
    assert_eq!(all.refusal, Some("one key holds the load"), "{all:?}");
}

/// A load split's parts are kept from merges for the hold, and merge
/// only once cool: then, small, they merge back.
#[test]
fn load_splits_are_held_from_merges() {
    let r = loaded();
    let s = r.store();
    let rules = LoadRules {
        hold: Duration::from_secs(30),
        ..rules(8)
    };
    // Every range small: merges wanted, but for the load.
    let sizes = Sizes::split_past(1 << 30);
    let t0 = Instant::now();
    let mut pick = skewed(9);
    let mut sec = 0u64;
    let mut tick = |s: &nucleus_range::RangeStore, reads: u64, pick: &mut dyn FnMut() -> u64| {
        sec += 1;
        second(&r, reads, pick);
        s.balance_at(sizes, rules, t0 + Duration::from_secs(sec))
            .unwrap()
    };
    let mut split = 0;
    for _ in 0..4 {
        split += tick(s, 8000, &mut pick).load_splits;
    }
    assert!(split > 0);
    let many = s.ranges().len();
    // Cool from now on: still held until 30 s after the splits.
    for _ in 0..20 {
        let b = tick(s, 10, &mut pick);
        assert_eq!(b.merges, 0, "merged within the hold at {sec} s");
    }
    assert_eq!(s.ranges().len(), many);
    let mut merges = 0;
    for _ in 0..20 {
        merges += tick(s, 10, &mut pick).merges;
    }
    assert!(merges > 0 && s.ranges().len() < many, "{merges} merges");
    s.check().unwrap();
    // Rates are requests a second: 20 reads over two seconds, 10 a
    // second over the ranges.
    let t1 = t0 + Duration::from_secs(1000);
    s.balance_at(NO_SIZES, rules, t1).unwrap();
    second(&r, 20, &mut pick);
    s.balance_at(NO_SIZES, rules, t1 + Duration::from_secs(2))
        .unwrap();
    let total: f64 = s.ranges().iter().map(|d| s.load(d.id).unwrap()).sum();
    assert!((total - 10.0).abs() < 1e-9, "{total} requests a second");
}

/// A load split's part still hot is split again at the next check — it
/// is taken as hot already, sampled from the split on — not two checks
/// later.
#[test]
fn a_part_still_hot_splits_at_the_next_check() {
    let r = loaded();
    let s = r.store();
    let t0 = Instant::now();
    let mut pick = skewed(3);
    let mut at = |sec: u64| {
        second(&r, 32_000, &mut pick);
        s.balance_at(NO_SIZES, rules(8), t0 + Duration::from_secs(sec))
            .unwrap()
    };
    // The first check starts the clock (no rate before it).
    assert_eq!(at(1).load_splits, 0);
    assert_eq!(at(2).load_splits, 0, "hot once: sampled, not yet split");
    assert!(at(3).load_splits > 0, "hot twice: split");
    assert!(
        at(4).load_splits > 0,
        "its parts, four times past: split again"
    );
}

/// Two stores' ranges routed on one thread, of the same epoch (both cut
/// once): each request counted by its own store's range — a thread's
/// views are kept a store (PLAN.md §M18 S5).
#[test]
fn a_threads_views_are_kept_apart_by_store() {
    let (a, b) = (loaded(), loaded());
    for r in [&a, &b] {
        r.store().split(&key(KEYS / 2), false).unwrap();
    }
    let rules = LoadRules {
        per_second: 1e9,
        ..rules(8)
    };
    let t0 = Instant::now();
    for r in [&a, &b] {
        r.store().balance_at(NO_SIZES, rules, t0).unwrap();
    }
    // Through `a` below the cut, through `b` above it, in turn.
    for i in 0..100 {
        second(&a, 1, &mut || i);
        second(&b, 1, &mut || KEYS - 1 - i);
    }
    let rates = |r: &Ranged| {
        let s = r.store();
        s.balance_at(NO_SIZES, rules, t0 + Duration::from_secs(1))
            .unwrap();
        s.ranges()
            .iter()
            .map(|d| s.load(d.id).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(rates(&a), [100.0, 0.0]);
    assert_eq!(rates(&b), [0.0, 100.0]);
}
