// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Time zones: the IANA tz database nucleus carries (`tzdata.bin`, made
//! by `scripts/gen-tzdata.py` from a compiled database — the same on
//! every platform, read from no host's files), POSIX TZ strings, fixed
//! offsets and the abbreviations PostgreSQL's default set names.
//!
//! A zone answers two questions: the offset at an instant
//! ([`Tz::offset_at`]) and the instant a local time is
//! ([`Tz::to_utc`]).  A local time a zone skips (spring forward) is read
//! with the offset before the jump, one it repeats (fall back) with the
//! offset after it — PostgreSQL's rule (its manual, B.2).
//!
//! Offsets are seconds east of UTC (ISO 8601's sign); a POSIX string's
//! are west (`UTC+3` is three hours behind), as PostgreSQL reads them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// The database, as `scripts/gen-tzdata.py` wrote it.
static TZDATA: &[u8] = include_bytes!("tzdata.bin");

/// Seconds from the Unix epoch to 2000-01-01 (nucleus's timestamps').
const UNIX_TO_PG_SECS: i64 = 946_684_800;
const USECS: i64 = 1_000_000;

/// A local time type of a zone.
#[derive(Debug, Clone)]
struct LocalType {
    offset: i32,
    dst: bool,
    abbr: String,
}

/// A zone of the database: its transitions (Unix seconds) and the type
/// each begins, and the rule after the last.
#[derive(Debug)]
pub struct ZoneData {
    types: Vec<LocalType>,
    transitions: Vec<i64>,
    index: Vec<u8>,
    rule: Option<Posix>,
}

struct Database {
    version: String,
    zones: Vec<Arc<ZoneData>>,
    /// Lower-cased name → (name as written, zone).
    names: HashMap<String, (String, usize)>,
}

fn database() -> &'static Database {
    static DB: OnceLock<Database> = OnceLock::new();
    DB.get_or_init(|| read(TZDATA).expect("tzdata.bin is nucleus's own"))
}

/// The tz database's version (`2026f`).
pub fn version() -> &'static str {
    &database().version
}

/// Every zone's name, sorted.
pub fn names() -> Vec<&'static str> {
    let mut v: Vec<&str> = database().names.values().map(|(n, _)| n.as_str()).collect();
    v.sort_unstable();
    v
}

fn read(b: &[u8]) -> Option<Database> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = b.get(at..at + n)?;
        at += n;
        Some(s)
    };
    if take(5)? != b"NCTZ\x01" {
        return None;
    }
    let n = take(1)?[0] as usize;
    let version = String::from_utf8(take(n)?.to_vec()).ok()?;
    let u16le = |s: &[u8]| u16::from_le_bytes([s[0], s[1]]) as usize;
    let datasets = u16le(take(2)?);
    let mut zones = Vec::with_capacity(datasets);
    for _ in 0..datasets {
        let ntypes = take(1)?[0] as usize;
        let mut types = Vec::with_capacity(ntypes);
        for _ in 0..ntypes {
            let h = take(6)?;
            let offset = i32::from_le_bytes([h[0], h[1], h[2], h[3]]);
            let abbr = String::from_utf8(take(h[5] as usize)?.to_vec()).ok()?;
            types.push(LocalType {
                offset,
                dst: h[4] != 0,
                abbr,
            });
        }
        let ntrans = u16le(take(2)?);
        let mut transitions = Vec::with_capacity(ntrans);
        let mut prev = 0i64;
        for _ in 0..ntrans {
            let (mut z, mut shift) = (0u64, 0);
            loop {
                let x = take(1)?[0];
                z |= u64::from(x & 0x7f) << shift;
                shift += 7;
                if x & 0x80 == 0 {
                    break;
                }
            }
            prev += ((z >> 1) as i64) ^ -((z & 1) as i64);
            transitions.push(prev);
        }
        let index = take(ntrans)?.to_vec();
        let n = take(1)?[0] as usize;
        let footer = std::str::from_utf8(take(n)?).ok()?;
        let rule = if footer.is_empty() {
            None
        } else {
            Some(Posix::parse(footer)?)
        };
        zones.push(Arc::new(ZoneData {
            types,
            transitions,
            index,
            rule,
        }));
    }
    let count = u16le(take(2)?);
    let mut names = HashMap::with_capacity(count);
    for _ in 0..count {
        let n = take(1)?[0] as usize;
        let name = String::from_utf8(take(n)?.to_vec()).ok()?;
        let z = u16le(take(2)?);
        names.insert(name.to_ascii_lowercase(), (name, z));
    }
    Some(Database {
        version,
        zones,
        names,
    })
}

// ------------------------------------------------------------ POSIX rules

/// A POSIX TZ string (`CET-1CEST,M3.5.0,M10.5.0/3`): a standard offset
/// and, with daylight time, its offset and the rules of its start and
/// end.  Offsets kept east of UTC.
#[derive(Debug, Clone, PartialEq)]
pub struct Posix {
    std_abbr: String,
    std: i32,
    dst: Option<(String, i32, Rule, Rule)>,
}

/// When daylight time starts or ends: a day of the year and a local time
/// (seconds, may be negative or past a day).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Day {
    /// `Jn`: 1–365, February 29th never counted.
    Julian(u32),
    /// `n`: 0–365, counting February 29th.
    Zero(u32),
    /// `Mm.w.d`: day `d` (0 Sunday) of week `w` (5: the last) of month `m`.
    Month(u32, u32, u32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Rule {
    day: Day,
    time: i32,
}

struct Cursor<'s> {
    s: &'s [u8],
    at: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.at).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        std::str::from_utf8(&self.s[start..self.at])
            .ok()?
            .parse()
            .ok()
    }
    /// `<+03>` or three or more letters.
    fn abbr(&mut self) -> Option<String> {
        let start = self.at;
        if self.eat(b'<') {
            while self.peek().is_some_and(|c| c != b'>') {
                self.at += 1;
            }
            let a = std::str::from_utf8(&self.s[start + 1..self.at])
                .ok()?
                .to_string();
            self.eat(b'>').then_some(a)
        } else {
            while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                self.at += 1;
            }
            (self.at - start >= 3)
                .then(|| String::from_utf8_lossy(&self.s[start..self.at]).into_owned())
        }
    }
    /// `[+-]hh[:mm[:ss]]`, as seconds.
    fn time(&mut self, signed: bool) -> Option<i32> {
        let sign = if signed && self.eat(b'-') {
            -1
        } else {
            if signed {
                self.eat(b'+');
            }
            1
        };
        let h = self.number()?;
        let m = if self.eat(b':') { self.number()? } else { 0 };
        let s = if self.eat(b':') { self.number()? } else { 0 };
        if h > 167 || m > 59 || s > 59 {
            return None;
        }
        Some(sign * (h * 3600 + m * 60 + s) as i32)
    }
    fn rule(&mut self) -> Option<Rule> {
        let day = if self.eat(b'J') {
            let n = self.number()?;
            (1..=365).contains(&n).then_some(Day::Julian(n))?
        } else if self.eat(b'M') {
            let m = self.number()?;
            if !self.eat(b'.') {
                return None;
            }
            let w = self.number()?;
            if !self.eat(b'.') {
                return None;
            }
            let d = self.number()?;
            ((1..=12).contains(&m) && (1..=5).contains(&w) && d <= 6)
                .then_some(Day::Month(m, w, d))?
        } else {
            let n = self.number()?;
            (n <= 365).then_some(Day::Zero(n))?
        };
        let time = if self.eat(b'/') {
            self.time(true)?
        } else {
            7200
        };
        Some(Rule { day, time })
    }
}

impl Posix {
    /// Parses a POSIX TZ string; `None` if it is not one.
    pub fn parse(s: &str) -> Option<Posix> {
        let mut c = Cursor {
            s: s.as_bytes(),
            at: 0,
        };
        let std_abbr = c.abbr()?;
        let std = -c.time(true)?;
        let dst = if c.peek().is_some() {
            let abbr = c.abbr()?;
            let off = if c.peek().is_some_and(|x| x != b',') {
                -c.time(true)?
            } else {
                std + 3600
            };
            let (start, end) = if c.eat(b',') {
                let start = c.rule()?;
                if !c.eat(b',') {
                    return None;
                }
                (start, c.rule()?)
            } else {
                // No rules: the United States', PostgreSQL's default.
                (
                    Rule {
                        day: Day::Month(3, 2, 0),
                        time: 7200,
                    },
                    Rule {
                        day: Day::Month(11, 1, 0),
                        time: 7200,
                    },
                )
            };
            Some((abbr, off, start, end))
        } else {
            None
        };
        (c.at == c.s.len()).then_some(Posix { std_abbr, std, dst })
    }

    /// The offset and whether it is daylight time at Unix second `t`.
    fn at(&self, t: i64) -> (i32, bool, &str) {
        let Some((abbr, dst, start, end)) = &self.dst else {
            return (self.std, false, &self.std_abbr);
        };
        let year = civil_year(t + i64::from(self.std));
        let begins = rule_instant(year, *start) - i64::from(self.std);
        let ends = rule_instant(year, *end) - i64::from(*dst);
        let in_dst = if begins < ends {
            begins <= t && t < ends
        } else {
            !(ends <= t && t < begins)
        };
        if in_dst {
            (*dst, true, abbr)
        } else {
            (self.std, false, &self.std_abbr)
        }
    }
}

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_year(t: i64) -> i64 {
    let z = t.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(m <= 2)
}

fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// A rule's local time in `year`, as Unix seconds of that local clock.
fn rule_instant(year: i64, r: Rule) -> i64 {
    let day = match r.day {
        Day::Julian(n) => {
            let n = i64::from(n);
            days_from_civil(year, 1, 1) + n - 1 + i64::from(leap(year) && n >= 60)
        }
        Day::Zero(n) => days_from_civil(year, 1, 1) + i64::from(n),
        Day::Month(m, w, d) => {
            let first = days_from_civil(year, m, 1);
            // 1970-01-01 was a Thursday (4).
            let wd = (first + 4).rem_euclid(7);
            let mut day = first + (i64::from(d) - wd).rem_euclid(7) + 7 * (i64::from(w) - 1);
            let next = if m == 12 {
                days_from_civil(year + 1, 1, 1)
            } else {
                days_from_civil(year, m + 1, 1)
            };
            while day >= next {
                day -= 7;
            }
            day
        }
    };
    day * 86_400 + i64::from(r.time)
}

// ------------------------------------------------------------------ zones

/// A time zone: one of the database's, a POSIX string, or a fixed offset.
#[derive(Debug, Clone)]
pub enum Tz {
    /// A zone of the database.
    Zone(Arc<ZoneData>),
    /// A POSIX TZ string.
    Posix(Posix),
    /// A fixed offset, seconds east.
    Fixed(i32),
}

impl Tz {
    /// UTC.
    pub const UTC: Tz = Tz::Fixed(0);

    /// The offset (seconds east of UTC) at Unix second `t`.
    fn offset_unix(&self, t: i64) -> i32 {
        match self {
            Tz::Fixed(o) => *o,
            Tz::Posix(p) => p.at(t).0,
            Tz::Zone(z) => {
                let i = z.transitions.partition_point(|&x| x <= t);
                if i == z.transitions.len()
                    && let Some(rule) = &z.rule
                {
                    return rule.at(t).0;
                }
                let ty = if i == 0 { 0 } else { z.index[i - 1] as usize };
                z.types.get(ty).map_or(0, |ty| ty.offset)
            }
        }
    }

    /// The abbreviation at Unix second `t` (`CET`, `+03`).
    pub fn abbreviation(&self, ts: i64) -> String {
        let t = ts.div_euclid(USECS) + UNIX_TO_PG_SECS;
        match self {
            Tz::Fixed(o) => offset_text(*o),
            Tz::Posix(p) => p.at(t).2.to_string(),
            Tz::Zone(z) => {
                let i = z.transitions.partition_point(|&x| x <= t);
                if i == z.transitions.len()
                    && let Some(rule) = &z.rule
                {
                    return rule.at(t).2.to_string();
                }
                let ty = if i == 0 { 0 } else { z.index[i - 1] as usize };
                z.types
                    .get(ty)
                    .map_or_else(String::new, |ty| ty.abbr.clone())
            }
        }
    }

    /// Whether the instant `ts` is in daylight time.
    pub fn is_dst(&self, ts: i64) -> bool {
        let t = ts.div_euclid(USECS) + UNIX_TO_PG_SECS;
        match self {
            Tz::Fixed(_) => false,
            Tz::Posix(p) => p.at(t).1,
            Tz::Zone(z) => {
                let i = z.transitions.partition_point(|&x| x <= t);
                if i == z.transitions.len()
                    && let Some(rule) = &z.rule
                {
                    return rule.at(t).1;
                }
                let ty = if i == 0 { 0 } else { z.index[i - 1] as usize };
                z.types.get(ty).is_some_and(|ty| ty.dst)
            }
        }
    }

    /// The offset (seconds east) at the instant `ts` (µs since
    /// 2000-01-01 UTC).
    pub fn offset_at(&self, ts: i64) -> i32 {
        self.offset_unix(ts.div_euclid(USECS) + UNIX_TO_PG_SECS)
    }

    /// The local time (µs since 2000-01-01 on the zone's clock) of the
    /// instant `ts`.
    pub fn to_local(&self, ts: i64) -> i64 {
        ts.saturating_add(i64::from(self.offset_at(ts)) * USECS)
    }

    /// The instant of the local time `local`: in a gap, with the offset
    /// before it; where the clock repeats, with the offset after.
    pub fn to_utc(&self, local: i64) -> i64 {
        if let Tz::Fixed(o) = self {
            return local.saturating_sub(i64::from(*o) * USECS);
        }
        const DAY: i64 = 86_400 * USECS;
        let before = self.offset_at(local.saturating_sub(DAY));
        let after = self.offset_at(local.saturating_add(DAY));
        let fits = |o: i32| self.offset_at(local - i64::from(o) * USECS) == o;
        let o = match (fits(before), fits(after)) {
            (_, true) if before != after => after, // repeated: the later offset
            (true, _) => before,
            (false, true) => after,
            (false, false) => {
                // Neither side's (a gap, or a zone with several changes
                // within the day): the offset found at the local time read
                // as UTC, else the one before.
                let near = self.offset_at(local);
                if fits(near) { near } else { before }
            }
        };
        local.saturating_sub(i64::from(o) * USECS)
    }
}

/// `+01`, `+05:30`, `-03:30`, `+00:19:32`: an offset as PostgreSQL's ISO
/// style writes it.
pub fn offset_text(o: i32) -> String {
    let sign = if o < 0 { '-' } else { '+' };
    let a = o.unsigned_abs();
    let (h, m, s) = (a / 3600, a / 60 % 60, a % 60);
    match (m, s) {
        (0, 0) => format!("{sign}{h:02}"),
        (m, 0) => format!("{sign}{h:02}:{m:02}"),
        (m, s) => format!("{sign}{h:02}:{m:02}:{s:02}"),
    }
}

/// The abbreviations PostgreSQL's default set reads in input and after
/// `AT TIME ZONE` (seconds east), the common ones.
const ABBREVIATIONS: &[(&str, i32)] = &[
    ("acdt", 37_800),
    ("acst", 34_200),
    ("aedt", 39_600),
    ("aest", 36_000),
    ("akdt", -28_800),
    ("akst", -32_400),
    ("awst", 28_800),
    ("bst", 3600),
    ("cdt", -18_000),
    ("cest", 7200),
    ("cet", 3600),
    ("cst", -21_600),
    ("edt", -14_400),
    ("eest", 10_800),
    ("eet", 7200),
    ("est", -18_000),
    ("gmt", 0),
    ("hkt", 28_800),
    ("hst", -36_000),
    ("ist", 7200),
    ("jst", 32_400),
    ("kst", 32_400),
    ("mdt", -21_600),
    ("mest", 7200),
    ("met", 3600),
    ("msk", 10_800),
    ("mst", -25_200),
    ("nzdt", 46_800),
    ("nzst", 43_200),
    ("pdt", -25_200),
    ("pst", -28_800),
    ("sast", 7200),
    ("sgt", 28_800),
    ("ut", 0),
    ("utc", 0),
    ("west", 3600),
    ("wet", 0),
    ("z", 0),
    ("zulu", 0),
];

/// An abbreviation's offset (seconds east).
pub fn abbreviation(name: &str) -> Option<i32> {
    let lower = name.to_ascii_lowercase();
    ABBREVIATIONS
        .binary_search_by(|(a, _)| a.cmp(&lower.as_str()))
        .ok()
        .map(|i| ABBREVIATIONS[i].1)
}

/// A zone of the database by name (any case), its name as the database
/// writes it.
pub fn zone(name: &str) -> Option<(&'static str, Tz)> {
    let db = database();
    let (written, i) = db.names.get(&name.to_ascii_lowercase())?;
    Some((written.as_str(), Tz::Zone(db.zones[*i].clone())))
}

/// A `TimeZone` setting's zone: a name of the database, a POSIX TZ string
/// (`UTC+3`, `<+05:30>-05:30`) or a bare number of hours west (PostgreSQL
/// reads `'+5'` as a POSIX string too).
pub fn setting_zone(s: &str) -> Option<Tz> {
    let s = s.trim();
    if let Some((_, z)) = zone(s) {
        return Some(z);
    }
    if let Some(p) = Posix::parse(s) {
        return Some(match p.dst {
            None => Tz::Fixed(p.std),
            Some(_) => Tz::Posix(p),
        });
    }
    // `+05:30`, `-3`: POSIX's sign (west), without a name.
    let mut c = Cursor {
        s: s.as_bytes(),
        at: 0,
    };
    let west = c.time(true)?;
    (c.at == s.len()).then_some(Tz::Fixed(-west))
}

/// A zone as `AT TIME ZONE` and `timezone(zone, ts)` read it: an
/// abbreviation first (a fixed offset), then as the setting.
pub fn named(s: &str) -> Option<Tz> {
    abbreviation(s.trim())
        .map(Tz::Fixed)
        .or_else(|| setting_zone(s))
}

thread_local! {
    /// The session's zone, kept by its setting's text.
    static SESSION: RefCell<Option<(String, Tz)>> = const { RefCell::new(None) };
    /// The zone a session's rows are written in outside its statements
    /// ([`with_zone`]).
    static WRITING: RefCell<Option<Tz>> = const { RefCell::new(None) };
}

/// Runs `f` with `tz` as the session's zone: a session's rows written as
/// text after its statement ran (a shell's, PostgreSQL's protocol's).
pub fn with_zone<R>(tz: Tz, f: impl FnOnce() -> R) -> R {
    let prev = WRITING.with(|w| w.replace(Some(tz)));
    let r = f();
    WRITING.with(|w| w.replace(prev));
    r
}

/// The session's time zone (its `TimeZone` setting; UTC without one).
pub fn session() -> Tz {
    if let Some(tz) = WRITING.with(|w| w.borrow().clone()) {
        return tz;
    }
    match crate::expr::setting("timezone") {
        Some(setting) => of_setting(&setting),
        None => Tz::UTC,
    }
}

/// The zone of a `TimeZone` setting's text (UTC for one not valid), the
/// last one's kept.
pub fn of_setting(setting: &str) -> Tz {
    SESSION.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((s, tz)) = c.as_ref()
            && s == setting
        {
            return tz.clone();
        }
        let tz = setting_zone(setting).unwrap_or(Tz::UTC);
        *c = Some((setting.to_string(), tz.clone()));
        tz
    })
}

/// Whether the session's zone is UTC (no conversion to make).
pub fn session_is_utc() -> bool {
    matches!(session(), Tz::Fixed(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(s: &str) -> i64 {
        // `YYYY-MM-DD HH:MM:SS` as nucleus µs (UTC).
        let (d, t) = s.split_once(' ').unwrap();
        let p: Vec<i64> = d.split('-').map(|x| x.parse().unwrap()).collect();
        let q: Vec<i64> = t.split(':').map(|x| x.parse().unwrap()).collect();
        let days = days_from_civil(p[0], p[1] as u32, p[2] as u32);
        ((days * 86_400 + q[0] * 3600 + q[1] * 60 + q[2]) - UNIX_TO_PG_SECS) * USECS
    }

    #[test]
    fn the_database_reads() {
        assert!(names().len() > 500);
        assert!(!version().is_empty());
        let (name, _) = zone("europe/budapest").unwrap();
        assert_eq!(name, "Europe/Budapest");
    }

    #[test]
    fn offsets_through_the_years() {
        let (_, bud) = zone("Europe/Budapest").unwrap();
        assert_eq!(bud.offset_at(unix("2024-01-15 12:00:00")), 3600);
        assert_eq!(bud.offset_at(unix("2024-07-15 12:00:00")), 7200);
        // Past the database's transitions: its rule.
        assert_eq!(bud.offset_at(unix("2091-07-15 12:00:00")), 7200);
        assert_eq!(bud.offset_at(unix("2091-12-15 12:00:00")), 3600);
        let (_, ny) = zone("America/New_York").unwrap();
        assert_eq!(ny.offset_at(unix("2024-03-10 06:59:59")), -18_000);
        assert_eq!(ny.offset_at(unix("2024-03-10 07:00:00")), -14_400);
        let (_, kol) = zone("Asia/Kolkata").unwrap();
        assert_eq!(kol.offset_at(unix("2024-01-01 00:00:00")), 19_800);
        // The southern hemisphere: daylight time over the new year.
        let (_, syd) = zone("Australia/Sydney").unwrap();
        assert_eq!(syd.offset_at(unix("2090-01-10 00:00:00")), 39_600);
        assert_eq!(syd.offset_at(unix("2090-07-10 00:00:00")), 36_000);
    }

    #[test]
    fn local_times_in_gaps_and_repeats() {
        let (_, ny) = zone("America/New_York").unwrap();
        // 02:30 does not exist on 2018-03-11: read with -05 (before).
        assert_eq!(
            ny.to_utc(unix("2018-03-11 02:30:00")),
            unix("2018-03-11 07:30:00")
        );
        // 01:30 happens twice on 2018-11-04: the later, -05.
        assert_eq!(
            ny.to_utc(unix("2018-11-04 01:30:00")),
            unix("2018-11-04 06:30:00")
        );
        assert_eq!(
            ny.to_utc(unix("2018-07-01 12:00:00")),
            unix("2018-07-01 16:00:00")
        );
        assert_eq!(
            ny.to_local(unix("2018-07-01 16:00:00")),
            unix("2018-07-01 12:00:00")
        );
    }

    #[test]
    fn posix_strings() {
        let p = Posix::parse("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(p.std, 3600);
        assert_eq!(Posix::parse("<+0330>-3:30").unwrap().std, 12_600);
        assert_eq!(Posix::parse("EST5EDT").unwrap().dst.unwrap().1, -14_400);
        assert!(Posix::parse("Europe/Budapest").is_none());
        assert!(matches!(setting_zone("UTC+3"), Some(Tz::Fixed(-10_800))));
        assert!(matches!(setting_zone("+05:30"), Some(Tz::Fixed(-19_800))));
        assert!(matches!(named("pst"), Some(Tz::Fixed(-28_800))));
        assert!(setting_zone("Mars/Olympus").is_none());
        assert_eq!(offset_text(19_800), "+05:30");
        assert_eq!(offset_text(-3600), "-01");
        assert_eq!(offset_text(1172), "+00:19:32");
        assert!(ABBREVIATIONS.windows(2).all(|w| w[0].0 < w[1].0));
    }
}
