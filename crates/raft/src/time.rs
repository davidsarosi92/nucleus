// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Timestamps for transactions across ranges (PLAN.md §M21 T1, D29).
//!
//! A cluster takes its transactions' timestamps from one of two sources,
//! chosen when it is made ([`Source`]):
//!
//! - **The oracle** ([`Oracle`], the default): the driver — the system
//!   range's leader (§M20) — hands them out, in batches, each above every
//!   one handed out before, by it or by an earlier driver: it never hands
//!   one out at or above a *ceiling* until the system range holds a
//!   higher one, so a driver elected after it starts above all it gave
//!   (TiDB's PD keeps its oracle so).  Nothing is assumed of clocks.
//! - **Hybrid logical clocks** ([`Hlc`]; Kulkarni, Demirbas et al.,
//!   "Logical Physical Clocks", 2014, as CockroachDB and YugabyteDB use
//!   them): every node keeps its own, carried on every message between
//!   nodes, so an event's timestamp is above every one it could have
//!   seen; a clock further ahead than the cluster's offset bound is
//!   refused.  No central step, for clusters across regions.
//!
//! Both give a [`Hybrid`]: microseconds since the Unix epoch in the high
//! 52 bits, a counter in the low 12 (YugabyteDB's hybrid time is laid out
//! so) — so the two kinds compare, and a timestamp says roughly when it
//! was taken.  52 bits of microseconds last until 2112.
//!
//! Nothing here keeps a clock or does I/O: the caller passes the wall
//! clock's microseconds, and persists what it is told to.

use crate::codec::{Reader, Writer};

/// How many low bits are the logical counter.
const LOGICAL_BITS: u32 = 12;
const LOGICAL_MASK: u64 = (1 << LOGICAL_BITS) - 1;
const MAX_MICROS: u64 = (1 << (64 - LOGICAL_BITS)) - 1;

/// A hybrid timestamp: when (microseconds since the Unix epoch) and a
/// counter that orders what happened within one microsecond.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hybrid(u64);

impl Hybrid {
    /// The smallest.
    pub const ZERO: Hybrid = Hybrid(0);

    /// `micros` (capped at 2112) and `logical` (its low 12 bits).
    pub fn new(micros: u64, logical: u16) -> Self {
        Hybrid(micros.min(MAX_MICROS) << LOGICAL_BITS | u64::from(logical) & LOGICAL_MASK)
    }

    /// The first timestamp of microsecond `micros`.
    pub fn at(micros: u64) -> Self {
        Self::new(micros, 0)
    }

    /// As one number, in the same order.
    pub fn raw(self) -> u64 {
        self.0
    }

    /// From [`Hybrid::raw`].
    pub fn from_raw(raw: u64) -> Self {
        Hybrid(raw)
    }

    /// Its microseconds since the Unix epoch.
    pub fn micros(self) -> u64 {
        self.0 >> LOGICAL_BITS
    }

    /// Its counter.
    pub fn logical(self) -> u16 {
        (self.0 & LOGICAL_MASK) as u16
    }

    /// The next timestamp: the counter up by one — into the next
    /// microsecond when it is full.
    pub fn next(self) -> Self {
        Hybrid(self.0.saturating_add(1))
    }

    /// `n` timestamps on.
    pub fn plus(self, n: u64) -> Self {
        Hybrid(self.0.saturating_add(n))
    }
}

impl std::fmt::Display for Hybrid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.micros(), self.logical())
    }
}

/// Where a cluster's timestamps come from (PLAN.md D29), chosen when the
/// cluster is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    /// The driver's [`Oracle`] (the default).
    #[default]
    Oracle,
    /// Each node's [`Hlc`]; a clock further than `max_offset` microseconds
    /// from the others' is refused.
    Hlc {
        /// The bound on any two nodes' clocks' difference, in
        /// microseconds.
        max_offset: u64,
    },
}

impl Source {
    /// CockroachDB's default bound: 500 ms.
    pub const DEFAULT_MAX_OFFSET: u64 = 500_000;

    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            Source::Oracle => w.u8(1),
            Source::Hlc { max_offset } => {
                w.u8(2);
                w.u64(*max_offset);
            }
        }
    }

    pub(crate) fn decode(r: &mut Reader) -> Option<Self> {
        match r.u8()? {
            1 => Some(Source::Oracle),
            2 => Some(Source::Hlc {
                max_offset: r.u64()?,
            }),
            _ => None,
        }
    }
}

/// A clock refused: the remote one is ahead of this node's wall clock by
/// more than the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ahead {
    /// By how many microseconds.
    pub by: u64,
}

/// A node's hybrid logical clock.
#[derive(Debug, Clone)]
pub struct Hlc {
    last: Hybrid,
    max_offset: u64,
}

impl Hlc {
    /// A clock that refuses others ahead of it by more than `max_offset`
    /// microseconds.
    pub fn new(max_offset: u64) -> Self {
        Self {
            last: Hybrid::ZERO,
            max_offset,
        }
    }

    /// The bound, in microseconds.
    pub fn max_offset(&self) -> u64 {
        self.max_offset
    }

    /// The last timestamp it gave or took.
    pub fn last(&self) -> Hybrid {
        self.last
    }

    /// A timestamp for an event here (a message sent among them): above
    /// every one it gave or took, and at least the wall clock.
    pub fn now(&mut self, wall: u64) -> Hybrid {
        self.last = Hybrid::at(wall).max(self.last.next());
        self.last
    }

    /// `count` timestamps (at least one) for events here: the first, the
    /// rest following it.
    pub fn take(&mut self, count: u64, wall: u64) -> Hybrid {
        let first = self.now(wall);
        self.last = first.plus(count.max(1) - 1);
        first
    }

    /// Refuses clocks ahead by more than `max_offset` microseconds from now
    /// on.
    pub fn set_max_offset(&mut self, max_offset: u64) {
        self.max_offset = max_offset;
    }

    /// A message stamped `remote` arrived: the clock moves past it —
    /// unless it is further ahead of the wall clock than the bound, when
    /// it is refused and the clock left as it was.
    pub fn update(&mut self, remote: Hybrid, wall: u64) -> Result<Hybrid, Ahead> {
        let ahead = remote.micros().saturating_sub(wall);
        if ahead > self.max_offset {
            return Err(Ahead { by: ahead });
        }
        self.last = Hybrid::at(wall).max(self.last.max(remote).next());
        Ok(self.last)
    }

    /// Never below `floor` from now on (a node restarted: what it
    /// persisted it had given).
    pub fn raise(&mut self, floor: Hybrid) {
        self.last = self.last.max(floor);
    }
}

/// The driver's timestamp oracle.
///
/// It hands out timestamps below its *ceiling* only, and the ceiling is
/// raised — persisted in the system range, a while of timestamps ahead —
/// before any above it goes out; a driver starting (a new leader of the
/// system range) begins at the ceiling it loads.  So no timestamp is
/// handed out twice, and each is above every one handed out before it,
/// by this driver or an earlier one — as long as only a driver holding
/// its range's lease hands them out (no later driver can exist then).
/// Each is also at least the driver's wall clock, so it says roughly when
/// it was taken.  The ceiling is raised half a window early, so a request
/// waits for it only after a burst or a long pause.
#[derive(Debug, Clone)]
pub struct Oracle {
    last: Hybrid,
    ceiling: Hybrid,
    /// A ceiling being persisted.
    raising: Option<Hybrid>,
    /// The end of the largest request refused for want of a ceiling.
    want: Hybrid,
    /// Asked for timestamps since it started: only then is a ceiling
    /// raised ahead (a cluster that runs no transactions writes none).
    asked: bool,
    window: u64,
}

impl Oracle {
    /// How far ahead a ceiling is raised by default: 3 s of timestamps
    /// (PD's window).
    pub const WINDOW: u64 = 3_000_000;

    /// An oracle whose system range holds `ceiling` (or none:
    /// [`Hybrid::ZERO`]), raising it `window` microseconds ahead each
    /// time.
    pub fn start(ceiling: Hybrid, window: u64) -> Self {
        Self {
            last: ceiling,
            ceiling,
            raising: None,
            want: Hybrid::ZERO,
            asked: false,
            window: window.max(2),
        }
    }

    /// The ceiling the system range holds.
    pub fn ceiling(&self) -> Hybrid {
        self.ceiling
    }

    /// The last timestamp handed out (or the ceiling it started at).
    pub fn last(&self) -> Hybrid {
        self.last
    }

    /// `count` timestamps (at least one), the wall clock at `wall`: the
    /// first of them, the rest following it; `None` until a higher
    /// ceiling is persisted ([`Oracle::due`]).
    pub fn grant(&mut self, count: u64, wall: u64) -> Option<Hybrid> {
        self.asked = true;
        let first = Hybrid::at(wall).max(self.last.next());
        let end = first.plus(count.max(1));
        if end <= self.ceiling {
            self.last = Hybrid::from_raw(end.raw() - 1);
            return Some(first);
        }
        self.want = self.want.max(end);
        None
    }

    /// A ceiling to persist now, if one is due: asked for timestamps, and
    /// the wall clock less than half a window below the ceiling, or a
    /// request refused.  Persisted,
    /// it is [`Oracle::raised`]; lost, [`Oracle::raise_failed`].
    pub fn due(&mut self, wall: u64) -> Option<Hybrid> {
        if self.raising.is_some() || !self.asked {
            return None;
        }
        let early = Hybrid::at(wall.saturating_add(self.window / 2));
        if self.ceiling >= early && self.want <= self.ceiling {
            return None;
        }
        let c = self
            .want
            .max(Hybrid::at(wall.saturating_add(self.window)))
            .max(self.last.plus(1 << LOGICAL_BITS));
        self.raising = Some(c);
        Some(c)
    }

    /// The system range holds `ceiling` now.
    pub fn raised(&mut self, ceiling: Hybrid) {
        self.ceiling = self.ceiling.max(ceiling);
        if self.raising.is_some_and(|r| r <= self.ceiling) {
            self.raising = None;
        }
    }

    /// The ceiling's persisting failed: due again.
    pub fn raise_failed(&mut self) {
        self.raising = None;
    }

    /// The ceiling as the system range keeps it.
    pub fn encode_ceiling(ceiling: Hybrid) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(1);
        w.u64(ceiling.raw());
        w.0
    }

    /// From [`Oracle::encode_ceiling`].
    pub fn decode_ceiling(v: &[u8]) -> Option<Hybrid> {
        let mut r = Reader::new(v);
        (r.u8()? == 1).then_some(())?;
        let c = Hybrid::from_raw(r.u64()?);
        r.done().then_some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_platform::{Rng, SplitMix64};

    #[test]
    fn hybrid_orders_by_time_then_counter() {
        let a = Hybrid::new(10, 4095);
        assert_eq!(a.next(), Hybrid::at(11));
        assert!(Hybrid::new(10, 1) < Hybrid::new(10, 2));
        assert!(Hybrid::new(10, 4095) < Hybrid::at(11));
        assert_eq!((a.micros(), a.logical()), (10, 4095));
        assert_eq!(Hybrid::from_raw(a.raw()), a);
        assert_eq!(Hybrid::at(u64::MAX).micros(), MAX_MICROS);
        assert_eq!(Hybrid::new(7, 3).to_string(), "7.3");
    }

    #[test]
    fn a_clock_never_goes_back_and_passes_what_it_hears() {
        let mut c = Hlc::new(500);
        let a = c.now(1_000);
        assert_eq!(a, Hybrid::at(1_000));
        // The wall clock stepped back: the counter moves on.
        let b = c.now(900);
        assert_eq!(b, Hybrid::new(1_000, 1));
        // A message from a clock ahead, within the bound: past it.
        let r = Hybrid::new(1_300, 7);
        let d = c.update(r, 1_000).unwrap();
        assert_eq!(d, Hybrid::new(1_300, 8));
        assert!(c.now(1_001) > d);
        // Beyond the bound: refused, the clock as it was.
        let last = c.last();
        assert_eq!(c.update(Hybrid::at(2_000), 1_001), Err(Ahead { by: 999 }));
        assert_eq!(c.last(), last);
        c.raise(Hybrid::at(5_000));
        assert!(c.now(1_002) > Hybrid::at(5_000));
    }

    /// Causality over random clocks and messages: whatever a node stamps
    /// after hearing a message is above the message's stamp, and every
    /// node's stamps rise.
    #[test]
    fn stamps_follow_messages_on_random_clocks() {
        for seed in 0..200 {
            let rng = SplitMix64::new(seed);
            let n = 4;
            let offsets: Vec<i64> = (0..n).map(|_| rng.below(400) as i64 - 200).collect();
            let mut clocks: Vec<Hlc> = (0..n).map(|_| Hlc::new(500)).collect();
            let mut last = vec![Hybrid::ZERO; n];
            let mut flying: Vec<(usize, Hybrid)> = Vec::new();
            let mut t: i64 = 10_000;
            for _ in 0..500 {
                t += rng.below(50) as i64;
                let i = rng.below(n as u64) as usize;
                let wall = (t + offsets[i]) as u64;
                let stamp = if !flying.is_empty() && rng.below(2) == 0 {
                    let (to, m) = flying.swap_remove(rng.below(flying.len() as u64) as usize);
                    let wall = (t + offsets[to]) as u64;
                    let s = clocks[to].update(m, wall).expect("within the bound");
                    assert!(s > m, "seed {seed}");
                    assert!(s > last[to], "seed {seed}");
                    last[to] = s;
                    continue;
                } else {
                    clocks[i].now(wall)
                };
                assert!(stamp > last[i], "seed {seed}");
                last[i] = stamp;
                let to = rng.below(n as u64) as usize;
                flying.push((to, stamp));
            }
        }
    }

    #[test]
    fn the_oracle_raises_its_ceiling_before_it_passes_it() {
        let mut o = Oracle::start(Hybrid::ZERO, 1_000);
        assert_eq!(o.grant(10, 5_000), None, "no ceiling yet");
        let c = o.due(5_000).expect("a ceiling due");
        assert!(c >= Hybrid::at(6_000));
        assert_eq!(o.due(5_000), None, "one at a time");
        assert_eq!(o.grant(1, 5_000), None);
        o.raised(c);
        assert_eq!(o.grant(10, 5_000), Some(Hybrid::at(5_000)));
        // The wall clock behind: the counter goes on.
        assert_eq!(o.grant(1, 4_000), Some(Hybrid::new(5_000, 10)));
        assert_eq!(o.due(5_100), None, "more than half a window left");
        let c2 = o.due(5_600).expect("half a window left: due");
        assert!(c2 >= Hybrid::at(6_600));
        o.raise_failed();
        assert_eq!(o.due(5_600), Some(c2), "due again");
        assert_eq!(Oracle::decode_ceiling(&Oracle::encode_ceiling(c)), Some(c));
    }

    /// Drivers one after another, each starting from the ceiling the one
    /// before persisted (some raises lost), wall clocks of each driver's
    /// own, jumping back and forth: every timestamp handed out is unique
    /// and above all handed out before.
    #[test]
    fn drivers_in_turn_never_hand_out_a_timestamp_twice() {
        for seed in 0..200 {
            let rng = SplitMix64::new(seed);
            let mut persisted = Hybrid::ZERO;
            let mut highest = Hybrid::ZERO;
            let mut given = 0;
            for _driver in 0..8 {
                let mut o = Oracle::start(persisted, 2 + rng.below(5_000));
                let skew = rng.below(20_000);
                for _ in 0..200 {
                    let wall = 1_000_000 + skew + rng.below(10_000);
                    if let Some(c) = o.due(wall) {
                        if rng.below(5) == 0 {
                            o.raise_failed();
                        } else {
                            persisted = persisted.max(c);
                            o.raised(c);
                        }
                    }
                    let count = 1 + rng.below(50);
                    if let Some(first) = o.grant(count, wall) {
                        assert!(first > highest, "seed {seed}");
                        assert!(first.plus(count) <= o.ceiling(), "seed {seed}");
                        highest = first.plus(count - 1);
                        given += 1;
                    }
                }
            }
            assert!(given > 800, "seed {seed}: {given} granted");
        }
    }

    #[test]
    fn sources_round_trip() {
        for s in [
            Source::Oracle,
            Source::Hlc {
                max_offset: 250_000,
            },
        ] {
            let mut w = Writer::default();
            s.encode(&mut w);
            let mut r = Reader::new(&w.0);
            assert_eq!(Source::decode(&mut r), Some(s));
            assert!(r.done());
        }
    }
}
