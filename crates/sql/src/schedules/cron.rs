// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Cron's times: five fields — minute, hour, day of the month, month, day
//! of the week — or `@daily` and its kind, read in a time zone.
//!
//! Where cron's implementations differ: when both days are given (neither
//! begins with `*`) either will do, as POSIX says.  A line that names its
//! hours keeps to the clock on the wall: on the night the clock goes
//! forward a time it leaves out comes that much later, on the night it goes
//! back a time it shows twice comes once.  A line for every hour keeps to
//! the time that passes: each hour has its runs, both of the hour that
//! comes twice.

use crate::datetime::{date_to_ts, ts_to_date, ymd};
use crate::error::{Error, Result};
use crate::tz::Tz;

const MINUTE: i64 = 60_000_000;
const HOUR: i64 = 60 * MINUTE;

/// The days looked at for the next time: any date there is comes within
/// (a 29 February that is a Monday, over a century without its leap day).
const DAYS: i32 = 41 * 366;

/// A cron line.
#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    /// Sunday is 0.
    weekdays: u64,
    /// Whether the day must suit both fields (one begins with `*`).
    both: bool,
}

/// A field: its name, its least and greatest value, its values' names.
struct Field {
    name: &'static str,
    low: u32,
    high: u32,
    names: &'static [&'static str],
}

const FIELDS: [Field; 5] = [
    Field {
        name: "minute",
        low: 0,
        high: 59,
        names: &[],
    },
    Field {
        name: "hour",
        low: 0,
        high: 23,
        names: &[],
    },
    Field {
        name: "day of the month",
        low: 1,
        high: 31,
        names: &[],
    },
    Field {
        name: "month",
        low: 1,
        high: 12,
        names: &[
            "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
        ],
    },
    // (7 is Sunday too.)
    Field {
        name: "day of the week",
        low: 0,
        high: 7,
        names: &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
    },
];

fn wrong(text: &str, why: String) -> Error {
    Error::invalid_parameter(format!("invalid cron schedule '{text}': {why}")).with_hint(
        "Five fields: minute (0-59), hour (0-23), day of the month (1-31), month (1-12), day of \
         the week (0-7, Sunday is 0 and 7), as in '30 2 * * mon-fri'; or @hourly, @daily, \
         @weekly, @monthly, @yearly.",
    )
}

impl Field {
    fn value(&self, s: &str) -> std::result::Result<u32, String> {
        if let Some(i) = (self.names.iter()).position(|n| n.eq_ignore_ascii_case(s)) {
            return Ok(self.low + i as u32);
        }
        // (Digits alone: `+5` is no cron number.)
        let n = Some(s)
            .filter(|s| !s.is_empty() && s.len() < 4 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("\"{s}\" is not a {}", self.name))?;
        if n < self.low || n > self.high {
            return Err(format!(
                "{} {n} is not between {} and {}",
                self.name, self.low, self.high
            ));
        }
        Ok(n)
    }

    /// `*`, `5`, `1-5`, `*/15`, `8-18/2`, and several with commas.
    fn read(&self, s: &str) -> std::result::Result<u64, String> {
        let mut bits = 0;
        for part in s.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((r, n)) => {
                    let n = (n.parse::<u32>().ok())
                        .filter(|&n| n > 0 && n <= self.high)
                        .ok_or_else(|| format!("\"{n}\" is not a step of a {}", self.name))?;
                    (r, Some(n))
                }
                None => (part, None),
            };
            let (from, to) = if range == "*" {
                (self.low, self.high)
            } else if let Some((a, b)) = range.split_once('-') {
                let (a, b) = (self.value(a)?, self.value(b)?);
                // (`fri-sun`.)
                let b = if b == 0 && a > 0 && self.high == 7 {
                    7
                } else {
                    b
                };
                if b < a {
                    return Err(format!(
                        "the {} \"{range}\" ends before it begins",
                        self.name
                    ));
                }
                (a, b)
            } else {
                let a = self.value(range)?;
                // (`5/15`: from 5 on.)
                (a, if step.is_some() { self.high } else { a })
            };
            let mut n = from;
            while n <= to {
                bits |= 1 << n;
                n += step.unwrap_or(1);
            }
        }
        Ok(bits)
    }
}

impl Cron {
    /// The line `text`.
    pub fn parse(text: &str) -> Result<Cron> {
        let line = text.trim();
        let line = match line.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            l if l.starts_with('@') => {
                return Err(wrong(text, format!("there is no \"{l}\"")));
            }
            _ => line,
        };
        let parts: Vec<&str> = line.split_ascii_whitespace().collect();
        if parts.len() != 5 {
            return Err(wrong(text, format!("{} fields, not 5", parts.len())));
        }
        let mut bits = [0u64; 5];
        for (i, f) in FIELDS.iter().enumerate() {
            bits[i] = f.read(parts[i]).map_err(|e| wrong(text, e))?;
        }
        let [minutes, hours, days, months, weekdays] = bits;
        let c = Cron {
            minutes,
            hours,
            days,
            months,
            weekdays: weekdays | weekdays >> 7 & 1,
            both: parts[2].starts_with('*') || parts[4].starts_with('*'),
        };
        // (30 February.)
        if c.next(&Tz::UTC, 0).is_none() {
            return Err(wrong(text, "there is no such day".into()));
        }
        Ok(c)
    }

    fn on(&self, date: i32) -> bool {
        let (_, m, d) = ymd(date);
        // (2000-01-01, day 0, was a Saturday.)
        let w = (date + 6).rem_euclid(7);
        let day = self.days >> d & 1 == 1;
        let weekday = self.weekdays >> w & 1 == 1;
        self.months >> m & 1 == 1
            && if self.both {
                day && weekday
            } else {
                day || weekday
            }
    }

    /// The first time after `after` (µs since 2000-01-01 UTC), in `tz`.
    pub fn next(&self, tz: &Tz, after: i64) -> Option<i64> {
        const EVERY_HOUR: u64 = (1 << 24) - 1;
        if self.hours == EVERY_HOUR {
            return self.next_passing(tz, after);
        }
        // (A day early: a time left out by the clock may have moved past
        // midnight.)
        let today = ts_to_date(tz.to_local(after));
        for date in today - 1..today + DAYS {
            if !self.on(date) {
                continue;
            }
            let mut first: Option<i64> = None;
            for h in (0..24).filter(|h| self.hours >> h & 1 == 1) {
                for m in (0..60).filter(|m| self.minutes >> m & 1 == 1) {
                    let at = tz.to_utc(date_to_ts(date) + h * HOUR + m * MINUTE);
                    if at > after && first.is_none_or(|f| at < f) {
                        first = Some(at);
                    }
                }
            }
            if first.is_some() {
                return first;
            }
        }
        None
    }

    /// The same where every hour has its times: by the time that passes.
    fn next_passing(&self, tz: &Tz, after: i64) -> Option<i64> {
        let mut at = (after.div_euclid(MINUTE) + 1) * MINUTE;
        let last = ts_to_date(after) + DAYS;
        loop {
            let local = tz.to_local(at);
            let date = ts_to_date(local);
            if date > last {
                return None;
            }
            if !self.on(date) {
                // The next day's first minute.
                let next = tz.to_utc(date_to_ts(date + 1));
                at = next.max(at + MINUTE);
                continue;
            }
            let minute = (local - date_to_ts(date)).rem_euclid(HOUR) / MINUTE;
            if self.minutes >> minute & 1 == 1 {
                return Some(at);
            }
            at += MINUTE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datetime::{format_timestamp, parse_timestamp};

    fn ts(s: &str) -> i64 {
        parse_timestamp(s, false).unwrap()
    }

    /// The next `n` times of `line` in `zone` after `from` (UTC), in UTC.
    fn times(line: &str, zone: &str, from: &str, n: usize) -> Vec<String> {
        let c = Cron::parse(line).unwrap();
        let tz = crate::tz::setting_zone(zone).unwrap();
        let mut at = ts(from);
        (0..n)
            .map(|_| {
                at = c.next(&tz, at).unwrap();
                format_timestamp(at, false)
            })
            .collect()
    }

    #[test]
    fn plain_times() {
        assert_eq!(
            times("*/20 8-9 * * *", "UTC", "2026-12-27 09:10:30", 3),
            [
                "2026-12-27 09:20:00",
                "2026-12-27 09:40:00",
                "2026-12-28 08:00:00"
            ]
        );
        // After, not at.
        assert_eq!(
            times("0 3 * * *", "UTC", "2026-12-27 03:00", 1),
            ["2026-12-28 03:00:00"]
        );
        assert_eq!(
            times("0 0 29 feb *", "UTC", "2026-12-27", 2),
            ["2028-02-29 00:00:00", "2032-02-29 00:00:00"]
        );
        // Sunday by 0, 7, its name, and at a range's end.
        for sunday in ["0", "7", "sun", "SUN"] {
            assert_eq!(
                times(&format!("5 4 * * {sunday}"), "UTC", "2026-12-27 05:00", 1),
                ["2027-01-03 04:05:00"]
            );
        }
        assert_eq!(times("0 0 * * sat-sun", "UTC", "2026-12-27", 3).len(), 3);
        assert_eq!(
            times("@weekly", "UTC", "2026-12-21", 1),
            ["2026-12-27 00:00:00"]
        );
        assert_eq!(
            times("@hourly", "UTC", "2026-12-31 23:30", 1),
            ["2027-01-01 00:00:00"]
        );
        // From 10 on, by 25.
        assert_eq!(
            times("10/25 1 * * *", "UTC", "2026-12-27", 3),
            [
                "2026-12-27 01:10:00",
                "2026-12-27 01:35:00",
                "2026-12-28 01:10:00"
            ]
        );
    }

    #[test]
    fn either_day_will_do() {
        // The 13th, and Fridays.
        assert_eq!(
            times("0 0 13 * fri", "UTC", "2026-12-27", 3),
            [
                "2027-01-01 00:00:00",
                "2027-01-08 00:00:00",
                "2027-01-13 00:00:00"
            ]
        );
        // One that begins with `*` leaves the other alone to say.
        assert_eq!(
            times("0 0 */1 * fri", "UTC", "2026-12-27", 2),
            ["2027-01-01 00:00:00", "2027-01-08 00:00:00"]
        );
    }

    #[test]
    fn the_clock_changed() {
        let zone = "Europe/Budapest";
        // Forward, 02:00 to 03:00 on 2027-03-28: 02:30 comes an hour later.
        assert_eq!(
            times("30 2 * * *", zone, "2027-03-27 00:00", 3),
            [
                "2027-03-27 01:30:00",
                "2027-03-28 01:30:00",
                "2027-03-29 00:30:00"
            ]
        );
        // 02:30 and 03:30 fall together that night: one run.
        assert_eq!(
            times("30 2,3 * * *", zone, "2027-03-28 00:00", 2),
            ["2027-03-28 01:30:00", "2027-03-29 00:30:00"]
        );
        // Back, 03:00 to 02:00 on 2027-10-31: 02:30 comes twice, runs once.
        assert_eq!(
            times("30 2 * * *", zone, "2027-10-30 12:00", 2),
            ["2027-10-31 01:30:00", "2027-11-01 01:30:00"]
        );
        // Every hour: by the time that passes, each of them once.
        assert_eq!(
            times("30 * * * *", zone, "2027-10-30 23:45", 4),
            [
                "2027-10-31 00:30:00",
                "2027-10-31 01:30:00",
                "2027-10-31 02:30:00",
                "2027-10-31 03:30:00"
            ]
        );
        assert_eq!(
            times("0 * * * *", zone, "2027-03-28 00:00", 2),
            ["2027-03-28 01:00:00", "2027-03-28 02:00:00"]
        );
    }

    #[test]
    fn mistakes() {
        for (line, why) in [
            ("", "0 fields"),
            ("* * * *", "4 fields"),
            ("* * * * * *", "6 fields"),
            ("60 * * * *", "minute 60 is not between 0 and 59"),
            ("* 24 * * *", "hour 24"),
            ("* * 0 * *", "day of the month 0"),
            ("* * * 13 *", "month 13"),
            ("* * * * 8", "day of the week 8"),
            ("+5 * * * *", "\"+5\" is not a minute"),
            ("5- * * * *", "\"\" is not a minute"),
            ("9-5 * * * *", "ends before it begins"),
            ("*/0 * * * *", "\"0\" is not a step"),
            ("0 0 30 2 *", "no such day"),
            ("@reboot", "there is no \"@reboot\""),
            ("a * * * *", "\"a\" is not a minute"),
        ] {
            let e = Cron::parse(line).unwrap_err();
            assert_eq!(e.code, "22023");
            assert!(e.message.contains(why), "{line}: {}", e.message);
        }
    }
}
