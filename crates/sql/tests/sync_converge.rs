// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Sync under failures (PLAN.md §M16.7 Y5): devices that write offline
//! and reach the server in any order, through requests and answers lost
//! or doubled, devices and the server crashing (the simulation's file
//! system), end as their shapes of the server's state — under each rule
//! — with no write lost and none applied twice; and a device holds only
//! the rows its user may read.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::harness;
use nucleus_platform::sim::SimPlatform;
use nucleus_platform::{Rng, SplitMix64};
use nucleus_sql::parser::parse;
use nucleus_sql::{Output, Session, Value};

const MERGE_COLUMNS: &str = include_str!("merge_columns.sql");
const DEVICES: usize = 3;
const STEPS: usize = 400;
const KEYS: u64 = 6;

/// A database on a simulated platform, reopened after a crash.
struct Node {
    p: Arc<SimPlatform>,
    history: u64,
    kv: Option<Arc<dyn Kv>>,
    s: Option<Session>,
    user: Option<&'static str>,
    /// `sync_changes`, set in each session (a server's).
    how: Option<&'static str>,
    /// As a nucleus before 0.5.3: its request says no form.
    old: bool,
    /// An answer on its way, to come after others.
    late: Option<Value>,
}

impl Node {
    fn new(seed: u64, history: u64, user: Option<&'static str>) -> Node {
        let mut n = Node {
            p: Arc::new(SimPlatform::new(seed)),
            history,
            kv: None,
            s: None,
            user,
            how: None,
            old: false,
            late: None,
        };
        n.open();
        n
    }

    fn open(&mut self) {
        self.s = None;
        self.kv = None;
        let kv: Arc<dyn Kv> = Arc::new(
            Database::open_on(
                self.p.clone(),
                Path::new("/db"),
                Options {
                    history: self.history,
                    ..Options::default()
                },
            )
            .unwrap(),
        );
        let mut s = Session::new(kv.clone());
        if let Some(u) = self.user {
            s.login(u).unwrap();
        }
        if let Some(how) = self.how {
            s.execute(&format!("SET sync_changes = '{how}'")).unwrap();
        }
        self.kv = Some(kv);
        self.s = Some(s);
    }

    /// Crashed now: what was not durable is gone; opened again.
    fn crash(&mut self) {
        self.s = None;
        self.kv = None;
        self.p.sim_fs().crash();
        self.open();
    }

    fn s(&mut self) -> &mut Session {
        self.s.as_mut().unwrap()
    }

    /// Runs `sql`; an error from a crash the file system made reopens the
    /// database (`Err`), any other is the test's failure.
    fn exec(&mut self, sql: &str, params: &[Value]) -> Result<Option<Value>, ()> {
        let crashes = self.p.sim_fs().crash_count();
        let r = (|| {
            let mut out = None;
            for stmt in parse(sql)? {
                if let Output::Rows { mut rows, .. } = self.s().run(&stmt, params)? {
                    out = rows.pop().and_then(|mut r| r.pop());
                }
            }
            Ok::<_, nucleus_sql::Error>(out)
        })();
        match r {
            Ok(v) => Ok(v),
            Err(e) if self.p.sim_fs().crash_count() > crashes => {
                let _ = e;
                self.open();
                Err(())
            }
            Err(e) if e.code == "40001" || e.code == "23N01" => Err(()),
            Err(e) => panic!("{sql}: {e:?}"),
        }
    }

    fn texts(&mut self, sql: &str) -> Vec<String> {
        match self.s().execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows
                .iter()
                .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
                .collect(),
            other => panic!("{other:?}"),
        }
    }
}

/// How an exchange goes.
#[derive(Clone, Copy, Debug)]
enum Fault {
    None,
    RequestLost,
    AnswerLost,
    AnswerTwice,
    /// It comes after others ([`Node::late`]).
    AnswerLate,
}

/// One exchange of device `d` with the server; `false` when it failed
/// (a crash on either side, or a fault).
fn exchange(d: &mut Node, server: &mut Node, fault: Fault) -> bool {
    let Ok(Some(req)) = d.exec("SYNC REQUEST", &[]) else {
        return false;
    };
    if let Fault::RequestLost = fault {
        return false;
    }
    let mut req = req.render();
    if d.old {
        assert!(req.contains("\"form\": 1"), "{req}");
        req = req.replace("\"form\": 1", "\"form\": 0");
    }
    let Ok(Some(ans)) = server.exec("SYNC $1", &[Value::Text(req)]) else {
        return false;
    };
    let ans = Value::Text(ans.render());
    match fault {
        Fault::AnswerLost => false,
        Fault::AnswerLate => {
            d.late = Some(ans);
            false
        }
        Fault::AnswerTwice => {
            d.exec("SYNC APPLY $1", std::slice::from_ref(&ans)).is_ok()
                && d.exec("SYNC APPLY $1", &[ans]).is_ok()
        }
        _ => d.exec("SYNC APPLY $1", &[ans]).is_ok(),
    }
}

/// Exchanges until device `d` has nothing left to send, its copies whole.
fn settle(d: &mut Node, server: &mut Node) {
    for _ in 0..500 {
        if exchange(d, server, Fault::None)
            && d.texts("SELECT count(*) FROM nc_catalog.sync_outbox") == ["0"]
            && d.texts("SELECT count(*) FROM nc_catalog.sync_shapes WHERE NOT whole") == ["0"]
        {
            return;
        }
    }
    panic!("a device did not settle");
}

/// What one run checks: the devices' committed log rows, and those
/// whose commits a crash left unknown.
fn converge(seed: u64, rule: &str, history: u64) {
    // Each way of finding the changes (gh #76), copies in parts, and a
    // device that knows neither those nor changed columns (gh #79).
    for how in ["auto", "whole", "parts", "old"] {
        converge_by(seed, rule, history, how);
    }
}

fn converge_by(seed: u64, rule: &str, history: u64, how: &'static str) {
    let rng = SplitMix64::new(seed);
    let mut server = Node::new(seed, history, None);
    if how != "old" {
        server.how = Some(how);
        server.open();
    }
    server.exec(MERGE_COLUMNS, &[]).unwrap();
    server
        .exec(
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, v int, by text, a int, b int); \
                 CREATE TABLE log (device text, n int, PRIMARY KEY (device, n)); \
                 ALTER TABLE t SET (sync_conflict = '{rule}')"
            ),
            &[],
        )
        .unwrap();
    let mut devices: Vec<Node> = (0..DEVICES)
        .map(|i| Node::new(seed ^ (0x9e37 + i as u64), 0, None))
        .collect();
    for d in &mut devices {
        d.old = how == "old";
    }
    let mut committed: Vec<BTreeSet<u64>> = vec![BTreeSet::new(); DEVICES];
    let mut maybe: Vec<BTreeSet<u64>> = vec![BTreeSet::new(); DEVICES];
    let mut next = [0u64; DEVICES];
    for (i, d) in devices.iter_mut().enumerate() {
        d.exec(
            &format!(
                "SYNC SHAPE t AS SELECT * FROM t; \
                 SYNC SHAPE log AS SELECT * FROM log WHERE device = 'd{i}'"
            ),
            &[],
        )
        .unwrap();
        settle(d, &mut server);
    }
    for _ in 0..STEPS {
        let i = rng.below(DEVICES as u64) as usize;
        match rng.below(10) {
            // The device writes, offline or not: a row of `t` and its log.
            0..=3 => {
                let k = rng.below(KEYS);
                next[i] += 1;
                let n = next[i];
                let write = if rng.below(4) == 0 {
                    format!("DELETE FROM t WHERE id = {k}")
                } else if rng.below(2) == 0 {
                    // One column alone: what a merge keeps of both.
                    let c = ["a", "b"][rng.below(2) as usize];
                    format!("UPDATE t SET {c} = {n} WHERE id = {k}")
                } else {
                    format!(
                        "INSERT INTO t (id, v, by) VALUES ({k}, 1, 'd{i}') \
                         ON CONFLICT (id) DO UPDATE SET v = t.v + 1, by = 'd{i}'"
                    )
                };
                let sql = format!("BEGIN; {write}; INSERT INTO log VALUES ('d{i}', {n}); COMMIT");
                match devices[i].exec(&sql, &[]) {
                    Ok(_) => {
                        committed[i].insert(n);
                    }
                    Err(()) => {
                        maybe[i].insert(n);
                    }
                }
            }
            4 => {
                let k = rng.below(KEYS);
                let _ = server.exec(
                    &format!(
                        "INSERT INTO t (id, v, by) VALUES ({k}, 100, 'server') \
                         ON CONFLICT (id) DO UPDATE SET v = t.v + 100, by = 'server'"
                    ),
                    &[],
                );
            }
            5 if rng.below(8) == 0 => {
                // Another query for a shape: copied from its beginning, the
                // device's writes and the others' going on meanwhile.
                let least = rng.below(3) as i64 - 3;
                let q = [
                    format!("t AS SELECT * FROM t WHERE id > {least}"),
                    format!("log AS SELECT * FROM log WHERE device = 'd{i}' AND n > {least}"),
                ];
                let _ = devices[i].exec(&format!("SYNC SHAPE {}", q[rng.below(2) as usize]), &[]);
            }
            5..=7 => {
                // (What a server before 0.5.3 answers does not say to what.)
                if rng.below(4) == 0
                    && !devices[i].old
                    && let Some(late) = devices[i].late.take()
                {
                    let _ = devices[i].exec("SYNC APPLY $1", &[late]);
                    continue;
                }
                let fault = match rng.below(7) {
                    0 => Fault::RequestLost,
                    1 => Fault::AnswerLost,
                    2 => Fault::AnswerTwice,
                    3 => Fault::AnswerLate,
                    _ => Fault::None,
                };
                exchange(&mut devices[i], &mut server, fault);
            }
            8 => {
                if rng.below(2) == 0 {
                    devices[i].crash();
                } else {
                    // Within its next operations.
                    devices[i].p.sim_fs().crash_after_ops(1 + rng.below(60));
                }
            }
            _ => {
                if rng.below(2) == 0 {
                    server.crash();
                } else {
                    server.p.sim_fs().crash_after_ops(1 + rng.below(60));
                }
            }
        }
    }
    // The network heals and nothing crashes: every device settles, then
    // again (one's last writes change what the others hold).
    for d in &mut devices {
        d.p.sim_fs().crash_after_ops(u64::MAX / 2);
    }
    server.p.sim_fs().crash_after_ops(u64::MAX / 2);
    for _ in 0..2 {
        for d in &mut devices {
            settle(d, &mut server);
        }
    }
    let ctx = format!("seed {seed:#x}, {rule}, {how}");
    let table = server.texts("SELECT * FROM t ORDER BY id");
    for (i, d) in devices.iter_mut().enumerate() {
        assert_eq!(
            d.texts("SELECT * FROM t ORDER BY id"),
            table,
            "{ctx}: device {i}'s t"
        );
        let log = server.texts(&format!(
            "SELECT n FROM log WHERE device = 'd{i}' ORDER BY n"
        ));
        assert_eq!(
            d.texts("SELECT n FROM log ORDER BY n"),
            log,
            "{ctx}: device {i}'s log"
        );
        // None lost, none made up.
        let got: BTreeSet<u64> = log.iter().map(|n| n.parse().unwrap()).collect();
        assert!(
            got.is_superset(&committed[i]),
            "{ctx}: device {i} lost {:?}",
            committed[i].difference(&got).collect::<Vec<_>>()
        );
        let allowed: BTreeSet<u64> = committed[i].union(&maybe[i]).copied().collect();
        assert!(
            got.is_subset(&allowed),
            "{ctx}: device {i} made up {:?}",
            got.difference(&allowed).collect::<Vec<_>>()
        );
        // None applied twice (a second insert would be refused).
        assert_eq!(
            d.texts("SELECT count(*) FROM nc_sync_refused WHERE table_name = 'log'"),
            ["0"],
            "{ctx}: device {i}"
        );
    }
}

#[test]
fn devices_converge_under_lost_messages_and_crashes_when_the_server_wins() {
    harness::run("sync_converges_server_wins", 3, |seed| {
        converge(seed, "server_wins", 1_000_000)
    });
}

#[test]
fn devices_converge_under_lost_messages_and_crashes_when_the_last_writer_wins() {
    harness::run("sync_converges_last_writer_wins", 3, |seed| {
        converge(seed, "last_writer_wins", 1_000_000)
    });
}

#[test]
fn devices_converge_under_lost_messages_and_crashes_when_a_function_merges() {
    harness::run("sync_converges_merge", 3, |seed| {
        converge(seed, "merge:merge_columns", 1_000_000)
    });
}

#[test]
fn devices_converge_when_the_history_is_short() {
    harness::run("sync_converges_short_history", 2, |seed| {
        converge(seed, "server_wins", 3)
    });
}

#[test]
fn a_device_holds_only_what_its_user_may_read() {
    let mut server = Node::new(5, 1_000_000, None);
    server
        .exec(
            "CREATE TABLE notes (id int PRIMARY KEY, owner text, body text); \
             CREATE USER alice; GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO alice; \
             ALTER TABLE notes ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY mine ON notes USING (owner = current_user) WITH CHECK (owner = current_user); \
             INSERT INTO notes VALUES (1, 'alice', 'a'), (2, 'bob', 'b')",
            &[],
        )
        .unwrap();
    // The device's driver logs in as alice.
    let kv = server.kv.clone().unwrap();
    let mut alice = Session::new(kv.clone());
    alice.login("alice").unwrap();
    let mut as_alice = Node {
        p: server.p.clone(),
        history: 1_000_000,
        kv: Some(kv),
        s: Some(alice),
        user: Some("alice"),
        how: None,
        old: false,
        late: None,
    };
    let mut d = Node::new(6, 0, None);
    d.exec("SYNC SHAPE notes AS SELECT * FROM notes", &[])
        .unwrap();
    settle(&mut d, &mut as_alice);
    assert_eq!(d.texts("SELECT * FROM notes"), ["1 alice a"]);
    // A row written for bob on the device is refused, and leaves.
    d.exec("INSERT INTO notes VALUES (3, 'bob', 'x')", &[])
        .unwrap();
    settle(&mut d, &mut as_alice);
    assert_eq!(d.texts("SELECT * FROM notes"), ["1 alice a"]);
    assert_eq!(d.texts("SELECT code FROM nc_sync_refused"), ["42501"]);
    // A row given to alice on the server comes.
    server
        .exec("UPDATE notes SET owner = 'alice' WHERE id = 2", &[])
        .unwrap();
    settle(&mut d, &mut as_alice);
    assert_eq!(d.texts("SELECT id FROM notes ORDER BY id"), ["1", "2"]);
}

#[test]
fn a_device_behind_the_history_gets_its_shape_whole() {
    let mut server = Node::new(7, 5, None);
    server
        .exec(
            "CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 2)",
            &[],
        )
        .unwrap();
    let mut d = Node::new(8, 0, None);
    d.exec("SYNC SHAPE t AS SELECT * FROM t", &[]).unwrap();
    settle(&mut d, &mut server);
    for i in 0..100 {
        server
            .exec(&format!("UPDATE t SET v = {i} WHERE id = 1"), &[])
            .unwrap();
    }
    server.exec("DELETE FROM t WHERE id = 2", &[]).unwrap();
    // The device writes meanwhile: its write is sent and kept.
    d.exec("INSERT INTO t VALUES (3, 3)", &[]).unwrap();
    let req = d.exec("SYNC REQUEST", &[]).unwrap().unwrap();
    let ans = server
        .exec("SYNC $1", &[Value::Text(req.render())])
        .unwrap()
        .unwrap();
    assert!(
        ans.render().contains(r#""reset": true"#),
        "{}",
        ans.render()
    );
    d.exec("SYNC APPLY $1", &[Value::Text(ans.render())])
        .unwrap();
    // The row deleted on the server is gone from the device.
    assert_eq!(d.texts("SELECT * FROM t ORDER BY id"), ["1 99", "3 3"]);
    assert_eq!(server.texts("SELECT * FROM t ORDER BY id"), ["1 99", "3 3"]);
}
