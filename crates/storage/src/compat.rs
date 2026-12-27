// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A database's level and the gates behind it (PLAN.md §M29 U1).
//!
//! A database keeps its **level** — the newest set of formats it may be
//! written in — and two releases: the one that raised it there and the
//! last one that opened it.  Each new version of a format, a Raft command
//! or a message between nodes is behind a [`Gate`]: written only while the
//! level reaches the gate's, read by every build that knows the gate.  A
//! build opens a database whose level it knows (every one from
//! [`OLDEST_LEVEL`] to [`LEVEL`]) and refuses a newer one, naming the
//! release that raised it; the level is raised only by finalization
//! (§M29 U2, U5), so until then an older build can still open what a
//! newer one has written.
//!
//! The level lives in the data file's header, in meta slots of their own
//! ([`META_LEVEL`], [`META_RAISED_BY`], [`META_OPENED_BY`]): builds before
//! these slots ignore them, and a file they wrote reads as level 1.

/// The newest level this build writes: every gate's at most.
pub const LEVEL: u32 = 1;

/// The level of a server's main database once it has others beside it
/// (PLAN.md §M30 A11): raised when the first is made, so that a release
/// which would open the main one alone, and miss the others, refuses it.  A
/// database without others stays at [`LEVEL`].
pub const SEVERAL_DATABASES: u32 = 2;

/// The newest level this build opens; [`LEVEL`] is what it writes unasked.
pub const READS: u32 = SEVERAL_DATABASES;

/// The oldest level this build opens.
pub const OLDEST_LEVEL: u32 = 1;

/// The newest level of a *cluster* this build's nodes read: what they tell
/// the driver, and what a new cluster starts at.  A ladder of its own
/// (gh #61): what only a cluster's nodes write — a Raft command, a range's
/// stored state — is no reason for every database to be backed up and
/// raised at its next open, and the nodes' stores stay at the databases'
/// level, so a node of a cluster not yet finalized goes back to the
/// release before.
pub const CLUSTER_LEVEL: u32 = 3;

/// Where a gate's formats go, which decides when it may open (YugabyteDB's
/// AutoFlags' classes; PLAN.md §M29).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateKind {
    /// Between a cluster's nodes only: on once every node runs a build
    /// that knows it, off again if one is rolled back.
    Wire,
    /// Kept in a database: on at finalization only, never off.
    Persisted,
    /// Seen outside the database: backups, sync, replicas outside a
    /// cluster, drivers — on at finalization, after the others.
    External,
}

/// A change in what is written: its name, the level that opens it, where
/// it goes, and the formats (`scripts/compat.py`'s names) it changes.
/// Gates are never removed or renamed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    /// Its name, unique.
    pub name: &'static str,
    /// The level from which it is written.
    pub level: u32,
    /// Where what it guards goes.
    pub kind: GateKind,
    /// The formats it changes (`scripts/compat.py`'s `FORMATS` names).
    pub formats: &'static [&'static str],
}

/// Every gate, oldest first.  Level 1 is the formats of the first release
/// (none gated: there was nothing before it).
pub const GATES: &[Gate] = &[];

/// What a release before 0.5.0 would miss and go on without (PLAN.md §M30):
/// a trigger not run, a view, schema, domain or function not there, a
/// foreign key taken for one checked at once, a token taken for one of
/// every database.  A database is raised to it when the first of them is
/// made, as by [`SEVERAL_DATABASES`]; one that has none stays at [`LEVEL`].
pub const SQL_OBJECTS: Gate = Gate {
    name: "sql-objects",
    level: 2,
    kind: GateKind::Persisted,
    formats: &["tables", "tokens"],
};
/// The gates a database is raised to when it first needs one, not at its
/// open: up to [`READS`].
pub const WHEN_USED: &[Gate] = &[SQL_OBJECTS];
/// [`SQL_OBJECTS`] on a cluster: refused until its level is there.
pub const CLUSTER_SQL_OBJECTS: Gate = Gate {
    name: "cluster-sql-objects",
    level: 3,
    kind: GateKind::Persisted,
    formats: &["tables", "tokens"],
};
/// MVCC collection on a cluster (gh #61): the command that collects a
/// range, and the threshold kept in its state.
pub const COLLECT: Gate = Gate {
    name: "cluster-collect",
    level: 2,
    kind: GateKind::Persisted,
    formats: &["range state"],
};

/// Every gate on a cluster's level ([`CLUSTER_LEVEL`]), oldest first.
pub const CLUSTER_GATES: &[Gate] = &[COLLECT, CLUSTER_SQL_OBJECTS];

/// Whether a database — a cluster, for its gates — at `level` may write what `gate` guards.
pub fn open(level: u32, gate: &Gate) -> bool {
    level >= gate.level
}

/// The header's meta slot of the level (0 in a file from before it: level
/// 1).
pub const META_LEVEL: usize = 4;
/// The meta slot of the release that raised the level ([`pack`]).
pub const META_RAISED_BY: usize = 5;
/// The meta slot of the last release that opened the database.
pub const META_OPENED_BY: usize = 6;

/// A release, as the meta slots keep it: 21 bits each for its major,
/// minor and patch numbers (0: not known).
pub fn pack(major: u64, minor: u64, patch: u64) -> u64 {
    const M: u64 = (1 << 21) - 1;
    ((major & M) << 42) | ((minor & M) << 21) | (patch & M)
}

/// A packed release as text (`"an older release"` for 0).
pub fn unpack(v: u64) -> String {
    const M: u64 = (1 << 21) - 1;
    if v == 0 {
        return "a release before levels".to_owned();
    }
    format!("{}.{}.{}", v >> 42, (v >> 21) & M, v & M)
}

/// This build's release, packed.
pub fn this_release() -> u64 {
    let n = |s: &str| s.parse::<u64>().unwrap_or(0);
    pack(
        n(env!("CARGO_PKG_VERSION_MAJOR")),
        n(env!("CARGO_PKG_VERSION_MINOR")),
        n(env!("CARGO_PKG_VERSION_PATCH")),
    )
}

/// A database's versions, as its header keeps them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Versions {
    /// Its level.
    pub level: u32,
    /// The release that raised it there ([`pack`]; 0: not known).
    pub raised_by: u64,
    /// The last release that opened it ([`pack`]; 0: not known).
    pub opened_by: u64,
}

impl Versions {
    /// From the header's meta slots.
    pub fn read(meta: impl Fn(usize) -> u64) -> Self {
        Self {
            level: match meta(META_LEVEL) {
                0 => 1,
                l => u32::try_from(l).unwrap_or(u32::MAX),
            },
            raised_by: meta(META_RAISED_BY),
            opened_by: meta(META_OPENED_BY),
        }
    }

    /// A new database's: this build's level, raised and opened by it.
    pub fn new_database() -> Self {
        let r = this_release();
        Self {
            level: LEVEL,
            raised_by: r,
            opened_by: r,
        }
    }

    /// Refuses a level this build does not open, naming what it needs.
    pub fn check(&self) -> crate::Result<()> {
        self.check_up_to(READS)
    }

    /// [`check`](Self::check) against `level` — the build's, or a test's
    /// stand-in for one not yet released.
    pub fn check_up_to(&self, level: u32) -> crate::Result<()> {
        if self.level > level {
            return Err(crate::Error::Newer(format!(
                "the database is at level {} (raised by nucleus {}); nucleus {} reads levels \
                 {OLDEST_LEVEL} to {level}: open it with nucleus {} or newer",
                self.level,
                unpack(self.raised_by),
                env!("CARGO_PKG_VERSION"),
                unpack(self.raised_by),
            )));
        }
        if self.level < OLDEST_LEVEL {
            return Err(crate::Error::NotADatabase(format!(
                "level {}, older than the oldest this build opens ({OLDEST_LEVEL}): upgrade it \
                 with an older nucleus first",
                self.level
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_pack_and_unpack() {
        assert_eq!(unpack(pack(0, 1, 0)), "0.1.0");
        assert_eq!(unpack(pack(12, 2_000_000, 3)), "12.2000000.3");
        assert!(pack(0, 2, 0) > pack(0, 1, 99));
        assert_eq!(
            unpack(this_release()),
            env!("CARGO_PKG_VERSION").split('-').next().unwrap()
        );
    }

    #[test]
    fn a_file_from_before_levels_is_level_1() {
        let v = Versions::read(|_| 0);
        assert_eq!(v.level, 1);
        assert!(v.check().is_ok());
    }

    #[test]
    fn a_newer_level_is_refused_naming_its_release() {
        let v = Versions {
            level: READS + 1,
            raised_by: pack(9, 8, 7),
            opened_by: pack(9, 8, 7),
        };
        let e = v.check().unwrap_err().to_string();
        assert!(
            e.contains("9.8.7") && e.contains(&format!("level {}", READS + 1)),
            "{e}"
        );
    }

    #[test]
    fn gates_are_unique_ordered_and_within_the_level() {
        let mut names = std::collections::HashSet::new();
        for (gates, top) in [
            (GATES, LEVEL),
            (WHEN_USED, READS),
            (CLUSTER_GATES, CLUSTER_LEVEL),
        ] {
            let mut last = 0;
            for g in gates {
                assert!(names.insert(g.name), "{} twice", g.name);
                assert!(
                    g.level >= last && g.level >= 2 && g.level <= top,
                    "{}",
                    g.name
                );
                assert!(!g.formats.is_empty(), "{} changes no format", g.name);
                last = g.level;
            }
        }
        let g = Gate {
            name: "example",
            level: 2,
            kind: GateKind::Persisted,
            formats: &["rows"],
        };
        assert!(!open(1, &g) && open(2, &g) && open(3, &g));
    }
}
