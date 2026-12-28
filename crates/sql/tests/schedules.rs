// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Schedules (PLAN.md §M30 A10): that each time due runs once, as its
//! owner, on its branch, and what is told of those that did not.  The
//! clock is the test's: what runs is looked at after it is moved.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::schedules::{Runner, serve};
use nucleus_sql::{Output, Session, Value};

struct Db {
    sim: Arc<SimPlatform>,
    kv: Arc<dyn Kv>,
    s: Session,
    runner: Option<Runner>,
}

/// A database whose clock stands at 2026-12-27 10:00 UTC.
fn db(seed: u64) -> Db {
    let sim = Arc::new(SimPlatform::new(seed));
    let kv: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            sim.clone(),
            std::path::Path::new("/db"),
            Options::in_memory(),
        )
        .unwrap(),
    );
    let mut d = Db {
        s: Session::new(kv.clone()),
        sim,
        kv,
        runner: None,
    };
    let to = d.one("SELECT extract(epoch FROM timestamptz '2026-12-27 10:00Z' - now())::bigint");
    d.ahead(to.parse().unwrap());
    d
}

impl Db {
    fn ahead(&self, seconds: u64) {
        self.sim.sim_clock().advance(Duration::from_secs(seconds));
    }

    /// Its schedules run from now on.
    fn serve(&mut self) {
        self.runner = Some(serve(self.kv.clone(), registry(), true));
    }

    fn run(&mut self, sql: &str) {
        self.s
            .execute(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    fn login(&self, user: &str) -> Session {
        let mut s = Session::new(self.kv.clone());
        s.login(user).unwrap();
        s
    }

    fn error(&mut self, sql: &str) -> (String, String) {
        match self.s.execute(sql) {
            Ok(o) => panic!("{sql}: ran ({o:?})"),
            Err(e) => (e.code.into(), e.message),
        }
    }

    fn rows(&mut self, sql: &str) -> Vec<String> {
        rows(&mut self.s, sql)
    }

    fn one(&mut self, sql: &str) -> String {
        self.rows(sql).remove(0)
    }

    /// Waits until `sql` answers `want`.
    fn until(&mut self, sql: &str, want: &[&str]) {
        let start = Instant::now();
        loop {
            let got = self.rows(sql);
            if got == want {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{sql}: {got:?}, not {want:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The statuses of `name`'s runs, as they come to be.
    fn went(&mut self, name: &str, want: &[&str]) {
        self.until(
            &format!(
                "SELECT status FROM nc_catalog.schedule_runs WHERE schedule = '{name}' ORDER BY run"
            ),
            want,
        );
    }

    fn told(&mut self) -> Vec<String> {
        (self.s.take_notices().into_iter())
            .map(|n| n.says.message)
            .collect()
    }
}

fn registry() -> Arc<nucleus_sql::ext::Registry> {
    nucleus_sql::ext::Registry::shared_builtin()
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// Each time due runs once; one failed is told, and the next still runs.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn each_time_once() {
    let mut d = db(1);
    d.run(
        "CREATE TABLE t (at timestamptz, who text);
         CREATE SCHEDULE q CRON '*/15 * * * *' AS
           INSERT INTO t VALUES (now(), current_user || current_setting('nucleus.front_end'))",
    );
    assert_eq!(
        d.told(),
        [
            "schedule \"q\" runs at 2026-12-27 10:15:00+00, 2026-12-27 10:30:00+00, \
             2026-12-27 10:45:00+00"
        ]
    );
    d.serve();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(d.rows("SELECT * FROM nc_catalog.schedule_runs").len(), 0);
    d.ahead(15 * 60);
    d.went("q", &["succeeded"]);
    d.ahead(15 * 60);
    d.went("q", &["succeeded"; 2]);
    assert_eq!(
        d.rows("SELECT at, who FROM t ORDER BY at"),
        [
            "2026-12-27 10:15:00+00 nucleusschedule",
            "2026-12-27 10:30:00+00 nucleusschedule"
        ]
    );
    // A failure: its error kept; taken back whole; the next one runs.
    d.run(
        "ALTER SCHEDULE q AS INSERT INTO t SELECT now(), (1 / count(*))::text FROM t WHERE false",
    );
    d.ahead(15 * 60);
    d.went("q", &["succeeded", "succeeded", "failed"]);
    d.run("ALTER SCHEDULE q AS DELETE FROM t");
    d.ahead(15 * 60);
    d.went("q", &["succeeded", "succeeded", "failed", "succeeded"]);
    assert_eq!(
        d.rows(
            "SELECT run, due::time, result, error_code, error FROM nc_catalog.schedule_runs
             WHERE run > 1 ORDER BY run"
        ),
        [
            "2 10:30:00 INSERT 0 1 NULL NULL",
            "3 10:45:00 NULL 22012 division by zero",
            "4 11:00:00 DELETE 2 NULL NULL"
        ]
    );
    assert_eq!(
        d.one("SELECT next_run::time, last_run::time, last_status FROM nc_catalog.schedules"),
        "11:15:00 11:00:00 succeeded"
    );
}

/// Times nobody was there for: one run makes them up, or none does.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn times_missed() {
    let mut d = db(2);
    d.run(
        "CREATE SCHEDULE a CRON '0 * * * *' AS SELECT 1;
         CREATE SCHEDULE b CRON '0 * * * *' ON MISSED SKIP AS SELECT 1",
    );
    d.ahead(5 * 3600 + 600);
    d.serve();
    d.went("a", &["succeeded"]);
    d.went("b", &["missed"]);
    assert_eq!(
        d.rows(
            "SELECT schedule, due::time, started::time FROM nc_catalog.schedule_runs ORDER BY 1"
        ),
        ["a 11:00:00 15:10:00", "b 11:00:00 NULL"]
    );
    // Not switched on again by what it missed while it was off.
    d.run("ALTER SCHEDULE a DISABLE; ALTER SCHEDULE b DISABLE");
    d.ahead(3 * 3600);
    d.run("ALTER SCHEDULE a ENABLE");
    std::thread::sleep(Duration::from_millis(1200));
    d.went("a", &["succeeded"]);
    assert_eq!(
        d.rows("SELECT name, is_enabled, next_run::time FROM nc_catalog.schedules"),
        ["a t 19:00:00", "b f NULL"]
    );
    // One that is off runs when asked.
    d.run("RUN SCHEDULE b");
    d.went("b", &["missed", "succeeded"]);
    assert_eq!(
        d.one("SELECT requested_by, result FROM nc_catalog.schedule_runs WHERE requested_by IS NOT NULL"),
        "nucleus 1 row"
    );
}

/// A run is not joined by the next, ends at its time limit, and can be
/// stopped as any statement.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_long_run() {
    let mut d = db(3);
    d.run(
        "CREATE PROCEDURE long() LANGUAGE plpgsql AS
           $$ BEGIN RAISE NOTICE 'begun'; LOOP PERFORM 1; END LOOP; END $$;
         CREATE SCHEDULE q CRON '* * * * *' AS CALL long()",
    );
    d.serve();
    d.ahead(60);
    d.went("q", &["running"]);
    assert_eq!(d.error("RUN SCHEDULE q").0, "55006");
    d.ahead(60);
    d.went("q", &["running", "skipped"]);
    d.until(
        "SELECT user_name, front_end, statement FROM nc_catalog.sessions WHERE front_end = 'schedule'",
        &["nucleus schedule CALL long()"],
    );
    d.run("SELECT nc_cancel_statement(id) FROM nc_catalog.sessions WHERE front_end = 'schedule'");
    d.went("q", &["failed", "skipped"]);
    assert_eq!(
        d.one("SELECT error_code, notices FROM nc_catalog.schedule_runs WHERE run = 1"),
        "57014 NOTICE: begun"
    );
    // (Set with the clock that stands still, its limit is of real time.)
    d.run("ALTER SCHEDULE q TIME LIMIT '50ms'");
    d.ahead(60);
    d.until(
        "SELECT status FROM nc_catalog.schedule_runs WHERE run = 3",
        &["running"],
    );
    // (Its statement may begin, and its limit with it, after the clock was
    // put on: again until it is over, short of the next minute.)
    for _ in 0..50 {
        d.ahead(1);
        std::thread::sleep(Duration::from_millis(100));
        if d.one("SELECT status FROM nc_catalog.schedule_runs WHERE run = 3") != "running" {
            break;
        }
    }
    d.went("q", &["failed", "skipped", "failed"]);
    // Dropped while it runs: it goes on, nothing is kept of it.
    d.run("ALTER SCHEDULE q TIME LIMIT '0'");
    d.ahead(60);
    d.went("q", &["failed", "skipped", "failed", "running"]);
    d.run("DROP SCHEDULE q");
    assert_eq!(d.rows("SELECT * FROM nc_catalog.schedule_runs").len(), 0);
    // Stopped with the runner.
    d.runner.take().unwrap().stop();
}

/// What ran when its process went is `unknown`, and not run again.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn lost_in_the_middle() {
    let mut d = db(4);
    d.run(
        "CREATE PROCEDURE long() LANGUAGE plpgsql AS $$ BEGIN LOOP PERFORM 1; END LOOP; END $$;
         CREATE SCHEDULE q CRON '0 * * * *' AS CALL long()",
    );
    d.serve();
    d.ahead(3600);
    d.went("q", &["running"]);
    // Another process has the database: the first is not heard of.
    let mut other = serve(d.kv.clone(), registry(), true);
    d.went("q", &["unknown"]);
    std::thread::sleep(Duration::from_millis(1100));
    d.went("q", &["unknown"]);
    assert_eq!(
        d.one("SELECT running_since, next_run::time FROM nc_catalog.schedules"),
        "NULL 12:00:00"
    );
    other.stop();
}

/// Stopped at any moment, it ends.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn stopped_at_any_moment() {
    let mut d = db(9);
    d.run("CREATE SCHEDULE q CRON '* * * * *' AS SELECT 1");
    for i in 0..300 {
        d.ahead(60);
        let mut r = serve(d.kv.clone(), registry(), true);
        std::thread::sleep(Duration::from_micros(i * 7));
        r.stop();
        assert_eq!(
            d.rows("SELECT * FROM nc_catalog.schedule_runs WHERE status = 'running'"),
            [""; 0]
        );
    }
}

/// It runs with its owner's rights, those it has when it runs.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn as_its_owner() {
    let mut d = db(5);
    d.run(
        "CREATE ROLE admin SUPERUSER LOGIN PASSWORD 'a';
         CREATE ROLE ann LOGIN PASSWORD 'a'; CREATE ROLE bob LOGIN PASSWORD 'b';
         CREATE TABLE secret (x int); CREATE TABLE t (x int);
         GRANT INSERT ON t TO ann",
    );
    let mut ann = d.login("ann");
    let make = "CREATE SCHEDULE q CRON '0 * * * *' AS INSERT INTO t VALUES (1)";
    assert_eq!(ann.execute(make).unwrap_err().code, "42501");
    d.run("GRANT CREATE ON DATABASE nucleus TO ann");
    // Not what its maker may not do.
    let e = ann
        .execute("CREATE SCHEDULE s CRON '0 * * * *' AS SELECT * FROM secret")
        .unwrap_err();
    assert_eq!(e.code, "42501");
    ann.execute(make).unwrap();
    // Another's is not there for one who is not an administrator.
    let mut bob = d.login("bob");
    assert!(rows(&mut bob, "SELECT * FROM nc_catalog.schedules").is_empty());
    for sql in [
        "ALTER SCHEDULE q DISABLE",
        "RUN SCHEDULE q",
        "DROP SCHEDULE q",
        "ALTER SCHEDULE q OWNER TO bob",
    ] {
        assert_eq!(bob.execute(sql).unwrap_err().code, "42501", "{sql}");
    }
    // Nor may its owner give it to one it is not.
    let e = ann.execute("ALTER SCHEDULE q OWNER TO admin").unwrap_err();
    assert_eq!(e.code, "42501");
    d.serve();
    d.ahead(3600);
    d.went("q", &["succeeded"]);
    // An administrator's change is still held to the owner's rights.
    let (code, _) = d.error("ALTER SCHEDULE q AS SELECT * FROM secret");
    assert_eq!(code, "42501");
    d.run("REVOKE INSERT ON t FROM ann");
    d.ahead(3600);
    d.went("q", &["succeeded", "failed"]);
    assert_eq!(
        d.one("SELECT error_code FROM nc_catalog.schedule_runs WHERE run = 2"),
        "42501"
    );
    let (code, message) = d.error("DROP ROLE ann");
    assert_eq!(code, "2BP01", "{message}");
    assert!(message.contains("schedule q"), "{message}");
    d.run("ALTER ROLE ann RENAME TO anna");
    assert_eq!(d.one("SELECT owner FROM nc_catalog.schedules"), "anna");
}

/// `ON BRANCH`: what it writes is the branch's; the branch gone, it is off
/// and stays so.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn on_a_branch() {
    let mut d = db(6);
    d.run("CREATE TABLE t (x int)");
    let (code, _) = d.error("CREATE SCHEDULE q EVERY '1 hour' ON BRANCH dev AS DELETE FROM t");
    assert_eq!(code, "3D000");
    d.run("CREATE BRANCH dev");
    let mut dev = Session::new(d.kv.branch("dev").unwrap());
    dev.execute("CREATE TABLE only_dev (x int)").unwrap();
    d.run("CREATE SCHEDULE q EVERY '1 hour' ON BRANCH dev AS INSERT INTO only_dev VALUES (1)");
    let e = dev
        .execute("CREATE SCHEDULE z EVERY '1 hour' AS DELETE FROM t")
        .unwrap_err();
    assert_eq!(e.code, "0A000");
    d.serve();
    d.ahead(3600);
    d.went("q", &["succeeded"]);
    assert_eq!(rows(&mut dev, "SELECT count(*) FROM only_dev"), ["1"]);
    assert!(rows(&mut dev, "SELECT * FROM nc_catalog.schedules").is_empty());
    drop(dev);
    // Reset, it stays on.
    d.run("CREATE TABLE only_dev (x int); ALTER BRANCH dev RESET");
    d.ahead(3600);
    d.went("q", &["succeeded"; 2]);
    assert_eq!(d.one("SELECT count(*) FROM only_dev"), "0");
    d.run("DROP BRANCH dev");
    assert_eq!(d.told(), ["schedules of the branch are off: q"]);
    let shown = "SELECT is_enabled, next_run, branch, reason FROM nc_catalog.schedules";
    assert_eq!(d.one(shown), "f NULL dev branch \"dev\" was dropped");
    for sql in ["ALTER SCHEDULE q ENABLE", "RUN SCHEDULE q"] {
        assert_eq!(d.error(sql).0, "3D000", "{sql}");
    }
    // One made again under its name is another.
    d.run("CREATE BRANCH dev");
    d.ahead(3600);
    std::thread::sleep(Duration::from_millis(1200));
    d.went("q", &["succeeded"; 2]);
    d.run("ALTER SCHEDULE q ENABLE");
    assert_eq!(
        d.one("SELECT is_enabled, reason FROM nc_catalog.schedules"),
        "t NULL"
    );
}

/// What is refused as it is made.
#[test]
fn mistakes() {
    let mut d = db(7);
    d.run("CREATE TABLE t (x int)");
    for (rest, code, why) in [
        ("AS DELETE FROM t", "42601", "needs CRON or EVERY"),
        ("CRON '0 0 * * *'", "42601", "AS"),
        ("CRON '0 0 * *' AS DELETE FROM t", "22023", "4 fields"),
        ("CRON '0 0 30 2 *' AS DELETE FROM t", "22023", "no such day"),
        (
            "CRON '@daily' TIME ZONE 'Mars' AS DELETE FROM t",
            "22023",
            "Mars",
        ),
        (
            "CRON '@daily' EVERY '1 h' AS DELETE FROM t",
            "42601",
            "not both",
        ),
        (
            "EVERY '1 h' TIME ZONE 'UTC' AS DELETE FROM t",
            "42601",
            "CRON",
        ),
        ("EVERY '1 month' AS DELETE FROM t", "0A000", "months"),
        (
            "EVERY '1 h' EVERY '2 h' AS DELETE FROM t",
            "42601",
            "redundant",
        ),
        ("EVERY '1 h' AS DELETE FROM nowhere", "42P01", "nowhere"),
        ("EVERY '1 h' AS DELETE FROM t WHERE y = 1", "42703", "y"),
        ("EVERY '1 h' AS DELETE FROM t WHERE x = $1", "42P02", "$1"),
        ("EVERY '1 h' AS CALL nothing()", "42883", "nothing"),
        ("EVERY '1 h' AS SET work_mem = '1MB'", "0A000", "session"),
        ("EVERY '1 h' AS BEGIN", "0A000", "session"),
        ("EVERY '1 h' AS LISTEN x", "0A000", "session"),
        ("EVERY '1 h' AS DROP SCHEDULE q", "0A000", "schedules"),
        (
            "EVERY '1 h' SET work_mem = '1MB' AS DELETE FROM t",
            "0A000",
            "work_mem",
        ),
    ] {
        let (c, message) = d.error(&format!("CREATE SCHEDULE q {rest}"));
        assert_eq!(c, code, "{rest}: {message}");
        assert!(message.contains(why), "{rest}: {message}");
    }
    for sql in [
        "ALTER SCHEDULE q ENABLE",
        "RUN SCHEDULE q",
        "DROP SCHEDULE q",
        "COMMENT ON SCHEDULE q IS 'x'",
    ] {
        assert_eq!(d.error(sql).0, "42704", "{sql}");
    }
    d.run("DROP SCHEDULE IF EXISTS q");
    d.run("CREATE SCHEDULE q EVERY '1 h' AS DELETE FROM t");
    d.run("CREATE SCHEDULE IF NOT EXISTS q EVERY '2 h' AS DELETE FROM t");
    assert_eq!(
        d.error("CREATE SCHEDULE q EVERY '1 h' AS DELETE FROM t").0,
        "42710"
    );
}

/// Its definition makes it again; a dump keeps whose it is.
#[test]
fn definitions() {
    let mut d = db(8);
    d.run(
        "CREATE SCHEMA app; CREATE TABLE app.t (x int); CREATE BRANCH dev;
         CREATE ROLE admin SUPERUSER LOGIN PASSWORD 'a'; CREATE ROLE ann;
         SET search_path = app, public;
         CREATE SCHEDULE \"Night run\" CRON '30 2 * * mon-fri' TIME ZONE 'Europe/Budapest'
           ON BRANCH dev ON MISSED SKIP TIME LIMIT '10 min' AS DELETE FROM t WHERE x = 'a;b'::text::int;
         RESET search_path;
         CREATE SCHEDULE e EVERY '90 seconds' SET app.x = 'y' AS SELECT 1;
         GRANT ALL ON app.t TO ann;
         ALTER SCHEDULE e OWNER TO ann; ALTER SCHEDULE e DISABLE;
         COMMENT ON SCHEDULE e IS 'It''s one'",
    );
    let shown = "SELECT kind, definition FROM nc_catalog.definitions
                 WHERE kind LIKE 'schedule%' ORDER BY position";
    let all = d.rows(shown);
    assert_eq!(
        all,
        [
            "schedule CREATE SCHEDULE \"Night run\" CRON '30 2 * * mon-fri' \
             TIME ZONE 'Europe/Budapest' ON BRANCH dev ON MISSED SKIP TIME LIMIT '600000ms' \
             SET search_path = app, public AS DELETE FROM app.t WHERE x = 'a;b'::text::int",
            "schedule CREATE SCHEDULE e EVERY '90 seconds' SET app.x = 'y' AS SELECT 1",
            "schedule owner ALTER SCHEDULE e OWNER TO ann",
            "schedule state ALTER SCHEDULE e DISABLE",
            "schedule comment COMMENT ON SCHEDULE e IS 'It''s one'",
        ]
    );
    let again = d.rows(
        "SELECT definition FROM nc_catalog.definitions WHERE kind LIKE 'schedule%' ORDER BY position",
    );
    d.run("ALTER SCHEDULE e RENAME TO f; DROP SCHEDULE \"Night run\", f");
    assert!(d.rows(shown).is_empty());
    for sql in again {
        d.run(&sql);
    }
    assert_eq!(d.rows(shown), all);
    // Changed in place: what is not said stays.
    d.run("ALTER SCHEDULE \"Night run\" CRON '@daily' ON BRANCH main TIME LIMIT '0' ON MISSED RUN");
    assert_eq!(
        d.one("SELECT definition FROM nc_catalog.schedules WHERE name = 'Night run'"),
        "CREATE SCHEDULE \"Night run\" CRON '@daily' TIME ZONE 'Europe/Budapest' \
         SET search_path = app, public AS DELETE FROM app.t WHERE x = 'a;b'::text::int"
    );
}
