// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A range's load (PLAN.md §M18 S4): requests counted by its server, and
//! while it runs hot a sample of them, from which a load split chooses
//! where to cut — `k` parts at once, by exact chains-on-chains
//! partitioning of the sampled keys' weights.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// When ranges split by load (PLAN.md §M18 S4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoadRules {
    /// A range serving more requests a second than this, two size checks
    /// in a row, is split by load; `0`: never.
    pub per_second: f64,
    /// At most this many parts from one load split (`2`: halving).
    pub parts: usize,
    /// A range made by a load split is kept from merging this long.
    pub hold: Duration,
}

impl LoadRules {
    /// 2,500 requests a second (CockroachDB's
    /// `kv.range_split.load_qps_threshold`), up to 8 parts at once, held
    /// from merges 5 minutes (its `kv.range_split.by_load_merge_delay`).
    pub const DEFAULT: Self = Self {
        per_second: 2500.0,
        parts: 8,
        hold: Duration::from_secs(300),
    };

    /// No load splits.
    pub const OFF: Self = Self {
        per_second: 0.0,
        parts: 2,
        hold: Duration::ZERO,
    };

    pub(crate) fn on(&self) -> bool {
        self.per_second > 0.0
    }
}

impl Default for LoadRules {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Counters striped over this many cache lines, so that threads serving
/// one hot range do not contend on one.
pub(crate) const STRIPES: usize = 8;

/// While sampling, one request in this many is offered to the reservoir.
const SAMPLE_EVERY: u32 = 4;

/// The reservoir's size: the requests a load split decides by.
pub(crate) const RESERVOIR: usize = 128;

/// The fewest requests offered before a load split is decided.
const MIN_OFFERED: u64 = 32;

/// A stripe of a range's counter, and a copy of whether the range is
/// sampled: a request reads and writes one cache line.
#[repr(align(128))]
#[derive(Default)]
struct Stripe {
    count: AtomicU64,
    sampling: AtomicBool,
}

static NEXT_STRIPE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static STRIPE: usize = NEXT_STRIPE.fetch_add(1, Ordering::Relaxed) % STRIPES;
    static TICK: Cell<u32> = const { Cell::new(0) };
    static RNG: Cell<u64> = const { Cell::new(0) };
}

/// This thread's sampling started afresh from `seed` — its reservoir's
/// random numbers, its count of requests to offer — so that a
/// deterministic simulation repeats its runs (PLAN.md §M23 B3).
pub fn reseed_thread(seed: u64) {
    RNG.with(|r| r.set(seed | 1));
    TICK.with(|t| t.set(0));
}

/// This thread's counter stripe.
pub(crate) fn stripe() -> usize {
    STRIPE.with(|&s| s)
}

/// A random number from a thread's own generator (xorshift, seeded from
/// the stripe), for the reservoir.
fn random() -> u64 {
    RNG.with(|r| {
        let mut x = r.get();
        if x == 0 {
            x = 0x9E37_79B9_7F4A_7C15 ^ STRIPE.with(|s| *s as u64 + 1);
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        r.set(x);
        x
    })
}

/// A request's keys within its range: a key, or a span from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sampled {
    pub key: Vec<u8>,
    /// `None`: a point request; `Some(None)`: a span to the range's end;
    /// `Some(Some(e))`: a span ending before `e`.
    pub span: Option<Option<Vec<u8>>>,
}

#[derive(Default)]
struct Sampler {
    offered: u64,
    kept: Vec<Sampled>,
    /// The highest and lowest key offered, and how many offers rose past
    /// the one or fell below the other: a clear direction (a sequential
    /// insert) that a split would not spread.
    high: Option<Vec<u8>>,
    low: Option<Vec<u8>>,
    rises: u64,
    falls: u64,
}

/// What a pass knows of a range's load.
#[derive(Default)]
struct Pass {
    /// The requests counted at the last pass, and when.
    count: u64,
    at: Option<Instant>,
    /// Requests a second since the pass before.
    rate: f64,
    /// Passes in a row it ran hot.
    hot: u32,
}

/// One range's load, kept beside its descriptor (and by a cluster's
/// node beside each range it leads, PLAN.md §M23 B3).
#[derive(Default)]
pub struct Load {
    counts: [Stripe; STRIPES],
    /// Whether its requests are sampled (the stripes hold copies).
    sampling: AtomicBool,
    sampler: Mutex<Sampler>,
    pass: Mutex<Pass>,
}

impl std::fmt::Debug for Load {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Load")
            .field("count", &self.count())
            .field("rate", &self.rate())
            .field("sampling", &self.sampling())
            .finish()
    }
}

/// What a range's load asks of a pass.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Nothing.
    Cool,
    /// Hot, not yet for long enough or not sampled enough.
    Warm,
    /// Split there (ascending cut keys).
    Split(Vec<Vec<u8>>),
    /// Hot, but no split spreads it: one direction, or the requests cross
    /// every cut.
    Refused(&'static str),
}

impl Load {
    /// A request served: counted, and while it runs hot offered to the
    /// sample now and then.
    pub fn note(&self, key: &[u8], span: Option<Option<&[u8]>>) {
        self.note_on(stripe(), key, span);
    }

    /// [`note`](Self::note) on counter stripe `stripe` ([`stripe`]: a
    /// router keeps its thread's, a thread-local's cost spared a request).
    pub(crate) fn note_on(&self, stripe: usize, key: &[u8], span: Option<Option<&[u8]>>) {
        let stripe = &self.counts[stripe % STRIPES];
        stripe.count.fetch_add(1, Ordering::Relaxed);
        if !stripe.sampling.load(Ordering::Relaxed) {
            return;
        }
        let offer = TICK.with(|t| {
            let n = t.get().wrapping_add(1);
            t.set(n);
            n.is_multiple_of(SAMPLE_EVERY)
        });
        if offer {
            self.offer(key, span);
        }
    }

    fn offer(&self, key: &[u8], span: Option<Option<&[u8]>>) {
        let mut s = lock(&self.sampler);
        s.offered += 1;
        match &s.high {
            Some(h) if key <= h.as_slice() => {}
            Some(_) => {
                s.rises += 1;
                s.high = Some(key.to_vec());
            }
            None => s.high = Some(key.to_vec()),
        }
        match &s.low {
            Some(l) if key >= l.as_slice() => {}
            Some(_) => {
                s.falls += 1;
                s.low = Some(key.to_vec());
            }
            None => s.low = Some(key.to_vec()),
        }
        // Reservoir sampling (Vitter's algorithm R): each offer kept with
        // the same chance.
        let item = || Sampled {
            key: key.to_vec(),
            span: span.map(|e| e.map(<[u8]>::to_vec)),
        };
        if s.kept.len() < RESERVOIR {
            s.kept.push(item());
        } else {
            let j = (random() % s.offered) as usize;
            if j < RESERVOIR {
                s.kept[j] = item();
            }
        }
    }

    /// A range just made (by a split or a merge) at `now`: its rate is
    /// taken from now; a load split's part `hot` — taken as one hot pass
    /// already, sampled from now — so that a part still hot at the next
    /// pass is split again then, not two passes later.
    pub fn begin(&self, now: Instant, hot: bool) {
        let mut p = lock(&self.pass);
        p.count = self.count();
        p.at = Some(now);
        p.hot = u32::from(hot);
        self.set_sampling(hot);
    }

    /// A request served, counted only — for a caller that finds its keys
    /// only at a cost, while [`sampling`](Self::sampling) is off.
    pub fn count_one(&self) {
        self.counts[stripe() % STRIPES]
            .count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Whether its requests are sampled now (it runs hot): a request's
    /// keys are wanted ([`note`](Self::note)).
    pub fn sampling(&self) -> bool {
        self.sampling.load(Ordering::Relaxed)
    }

    /// Sampling turned on or off, its stripes' copies too; whether it was.
    fn set_sampling(&self, on: bool) -> bool {
        let was = self.sampling.swap(on, Ordering::Relaxed);
        for s in &self.counts {
            s.sampling.store(on, Ordering::Relaxed);
        }
        was
    }

    fn count(&self) -> u64 {
        self.counts
            .iter()
            .map(|s| s.count.load(Ordering::Relaxed))
            .sum()
    }

    /// Requests a second at the last pass.
    pub fn rate(&self) -> f64 {
        lock(&self.pass).rate
    }

    /// A pass at `now`: the rate since the last, whether it runs hot, and
    /// once it ran hot two passes in a row with enough requests sampled,
    /// where a split spreads it (`start` its range's first key).
    pub fn pass(&self, now: Instant, rules: &LoadRules, start: &[u8]) -> Verdict {
        let mut p = lock(&self.pass);
        let count = self.count();
        let elapsed = p.at.map(|a| now.saturating_duration_since(a));
        p.rate = match elapsed {
            Some(e) if !e.is_zero() => (count - p.count) as f64 / e.as_secs_f64(),
            _ => 0.0,
        };
        p.count = count;
        p.at = Some(now);
        if !rules.on() || p.rate <= rules.per_second {
            p.hot = 0;
            if self.set_sampling(false) {
                *lock(&self.sampler) = Sampler::default();
            }
            return Verdict::Cool;
        }
        p.hot += 1;
        if !self.set_sampling(true) {
            return Verdict::Warm;
        }
        let mut s = lock(&self.sampler);
        if p.hot < 2 || s.offered < MIN_OFFERED {
            return Verdict::Warm;
        }
        let parts = ((p.rate / rules.per_second).ceil() as usize).clamp(2, rules.parts.max(2));
        let verdict = decide(&s, parts, start);
        // Sampled afresh for the next decision.
        *s = Sampler::default();
        verdict
    }
}

/// Where the sample says to cut (PLAN.md §M18 S4): CockroachDB's two
/// tests — balance, and few requests crossing a cut — and its refusals,
/// a clear direction; then up to `parts` parts at once whose heaviest is
/// as light as can be (chains-on-chains, [`bottleneck_cuts`]).
fn decide(s: &Sampler, parts: usize, start: &[u8]) -> Verdict {
    // One way only: a sequential insert, which a split moves along.
    if (s.rises.max(s.falls) * 10) > s.offered * 8 {
        return Verdict::Refused("one direction");
    }
    let mut keys: Vec<&[u8]> = s.kept.iter().map(|r| r.key.as_slice()).collect();
    keys.sort_unstable();
    keys.dedup();
    // A cut at keys[i] (i ≥ 1): weights of the distinct keys, each
    // request counted at its first key; crossings — a span from before the
    // cut reaching past it.
    let weight: Vec<u64> = keys
        .iter()
        .map(|k| s.kept.iter().filter(|r| r.key.as_slice() == *k).count() as u64)
        .collect();
    let total = s.kept.len() as u64;
    let allowed: Vec<bool> = keys
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            if i == 0 || c <= start {
                return false;
            }
            let crossing = s
                .kept
                .iter()
                .filter(|r| {
                    r.key.as_slice() < c
                        && match &r.span {
                            None => false,
                            Some(None) => true,
                            Some(Some(e)) => e.as_slice() > c,
                        }
                })
                .count() as u64;
            // A cut more than a quarter of the requests cross is no help.
            crossing * 4 <= total
        })
        .collect();
    let cuts = bottleneck_cuts(&weight, &allowed, parts);
    if cuts.is_empty() {
        let heaviest = weight.iter().copied().max().unwrap_or(0);
        return Verdict::Refused(if heaviest * 10 >= total * 9 {
            "one key holds the load"
        } else {
            "the requests cross every cut"
        });
    }
    // Each part's load as served: a request counted in every part it
    // touches (a scan crossing a cut, on both sides).  The heaviest as
    // heavy as nine tenths of the whole: no spread.
    let cut_keys: Vec<&[u8]> = cuts.iter().map(|&i| keys[i]).collect();
    let served = (0..=cut_keys.len())
        .map(|j| {
            let lo = if j == 0 { None } else { Some(cut_keys[j - 1]) };
            let hi = cut_keys.get(j).copied();
            s.kept
                .iter()
                .filter(|r| {
                    let k = r.key.as_slice();
                    let starts_before_hi = hi.is_none_or(|h| k < h);
                    let ends_after_lo = lo.is_none_or(|l| match &r.span {
                        None => k >= l,
                        Some(None) => true,
                        Some(Some(e)) => e.as_slice() > l,
                    });
                    starts_before_hi && ends_after_lo
                })
                .count() as u64
        })
        .max()
        .unwrap_or(0);
    if served * 10 >= total * 9 {
        let by_key = part_weights(&weight, &cuts).into_iter().max().unwrap_or(0);
        return Verdict::Refused(if by_key * 10 >= total * 9 {
            "one key holds the load"
        } else {
            "the requests cross every cut"
        });
    }
    Verdict::Split(cut_keys.into_iter().map(<[u8]>::to_vec).collect())
}

/// The weights of the parts `cuts` (ascending indexes, each a part's
/// first) make of `weight`.
pub(crate) fn part_weights(weight: &[u64], cuts: &[usize]) -> Vec<u64> {
    let mut bounds = vec![0];
    bounds.extend_from_slice(cuts);
    bounds.push(weight.len());
    bounds
        .windows(2)
        .map(|w| weight[w[0]..w[1]].iter().sum())
        .collect()
}

/// Chains-on-chains partitioning (Pınar and Aykanat, JPDC 2004): at most
/// `parts` contiguous parts of `weight`, cut only before an index
/// `allowed` says, whose heaviest part is as light as can be — the
/// least bottleneck found by binary search over the prefix sums' values,
/// each tried by the greedy probe (each part grown as far as it may go,
/// cut at the last allowed index: never worse than an earlier cut).
/// Exact.  The cuts (indexes, ascending), as few as reach that
/// bottleneck; none when no allowed cut makes it lighter than the whole.
pub fn bottleneck_cuts(weight: &[u64], allowed: &[bool], parts: usize) -> Vec<usize> {
    let total: u64 = weight.iter().sum();
    if weight.len() < 2 || parts < 2 {
        return Vec::new();
    }
    let probe = |b: u64| -> Option<Vec<usize>> {
        let mut cuts = Vec::new();
        let (mut sum, mut last_ok) = (0u64, None::<(usize, u64)>);
        let mut i = 0;
        while i < weight.len() {
            if weight[i] > b {
                return None;
            }
            if i > 0 && allowed[i] {
                last_ok = Some((i, sum));
            }
            if sum + weight[i] > b {
                // Cut at the last allowed index of this part.
                let (at, before) =
                    last_ok.filter(|(at, _)| *at > cuts.last().copied().unwrap_or(0))?;
                cuts.push(at);
                if cuts.len() >= parts {
                    return None;
                }
                sum -= before;
                last_ok = None;
                continue;
            }
            sum += weight[i];
            i += 1;
        }
        Some(cuts)
    };
    // The bottleneck is a sum of a contiguous run: search the values in
    // [max weight, total].
    let (mut lo, mut hi) = (weight.iter().copied().max().unwrap_or(0), total);
    let mut best = probe(hi).unwrap_or_default();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match probe(mid) {
            Some(c) => {
                hi = mid;
                best = c;
            }
            None => lo = mid + 1,
        }
    }
    if let Some(c) = probe(lo) {
        best = c;
    }
    if part_weights(weight, &best).into_iter().max().unwrap_or(0) >= total {
        return Vec::new();
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_platform::{Rng, SplitMix64};

    /// The least bottleneck over every way to cut, by brute force.
    fn brute(weight: &[u64], allowed: &[bool], parts: usize) -> u64 {
        let n = weight.len();
        let spots: Vec<usize> = (1..n).filter(|&i| allowed[i]).collect();
        let mut best = weight.iter().sum::<u64>();
        for mask in 0u32..(1 << spots.len()) {
            let cuts: Vec<usize> = spots
                .iter()
                .enumerate()
                .filter(|(j, _)| mask & (1 << j) != 0)
                .map(|(_, &i)| i)
                .collect();
            if cuts.len() + 1 > parts {
                continue;
            }
            best = best.min(part_weights(weight, &cuts).into_iter().max().unwrap());
        }
        best
    }

    #[test]
    fn chains_on_chains_is_exact() {
        let rng = SplitMix64::new(11);
        for _ in 0..3000 {
            let n = 1 + rng.below(12) as usize;
            let weight: Vec<u64> = (0..n)
                .map(|_| {
                    if rng.below(4) == 0 {
                        rng.below(60)
                    } else {
                        rng.below(8)
                    }
                })
                .collect();
            let allowed: Vec<bool> = (0..n).map(|_| rng.below(4) != 0).collect();
            let parts = 2 + rng.below(5) as usize;
            let cuts = bottleneck_cuts(&weight, &allowed, parts);
            let want = brute(&weight, &allowed, parts);
            let total: u64 = weight.iter().sum();
            if cuts.is_empty() {
                assert_eq!(
                    want, total,
                    "{weight:?} {allowed:?} {parts}: no cut, yet {want}"
                );
                continue;
            }
            assert!(cuts.len() < parts, "{cuts:?}");
            assert!(
                cuts.windows(2).all(|w| w[0] < w[1]) && cuts.iter().all(|&i| i > 0 && allowed[i])
            );
            let got = part_weights(&weight, &cuts).into_iter().max().unwrap();
            assert_eq!(got, want, "{weight:?} {allowed:?} {parts}: {cuts:?}");
        }
    }
}
