// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Live queries' shared runs (PLAN.md §M16.6 S4): subscriptions to the
//! same query, with the same parameters, by the same identity, take one
//! run a commit; any other identity, setting or parameter runs its own.
//! (A query over one table's rows applies each commit's rows itself, not
//! shared: the queries here have a limit, and run whole.)  The runs are
//! counted by the process's metrics: one test at a time.

use std::path::Path;
use std::sync::{Arc, Mutex};

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::metrics::{LIVE_APPLIED, LIVE_RUNS, LIVE_SHARED};
use nucleus_sql::parser::parse;
use nucleus_sql::{Output, Session, Value};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(7)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    }
}

/// The rows without `nc_ts`, rendered: `diff col…`.
fn diffs(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| {
            r[1..]
                .iter()
                .map(Value::render)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap();
}

/// Runs (whole, or a commit's rows applied) and shared results since
/// `from`.
fn counted(from: (u64, u64)) -> (u64, u64) {
    let (runs, shared) = now();
    (runs - from.0, shared - from.1)
}

fn now() -> (u64, u64) {
    (LIVE_RUNS.get() + LIVE_APPLIED.get(), LIVE_SHARED.get())
}

#[test]
fn subscriptions_to_the_same_query_share_each_run() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut w = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, g int, v text); \
         INSERT INTO t SELECT x, x % 3, 'v' || x FROM generate_series(1, 30) x",
    );
    let q = "SUBSCRIBE a AS SELECT id, v FROM t WHERE g = 1 LIMIT 100";
    let mut subs: Vec<Session> = (0..5).map(|_| Session::new(kv.clone())).collect();
    for s in &mut subs {
        assert_eq!(rows(s, q).len(), 10);
    }
    // One commit: one run, the others take it, each the same batch.
    let at = now();
    run(&mut w, "UPDATE t SET v = 'new' WHERE id = 4");
    for s in &mut subs {
        assert_eq!(diffs(s, "CHANGES a WAIT 1000"), ["-1 4 v4", "1 4 new"]);
    }
    assert_eq!(counted(at), (1, 4));
    // A commit to rows it does not hold: one run, the result unchanged, no
    // batch.
    let at = now();
    run(&mut w, "UPDATE t SET v = 'other' WHERE id = 5");
    for s in &mut subs {
        assert!(diffs(s, "CHANGES a WAIT 10").is_empty());
    }
    assert_eq!(counted(at), (1, 4));
    // One subscriber looks after each commit, another after three: its
    // batch is all three's, from the result it held.
    let at = now();
    let (first, rest) = subs.split_at_mut(1);
    let (a, b) = (&mut first[0], &mut rest[0]);
    for (i, id) in [7, 10, 13].into_iter().enumerate() {
        run(&mut w, &format!("UPDATE t SET v = 'x{i}' WHERE id = {id}"));
        assert_eq!(diffs(a, "CHANGES a WAIT 1000").len(), 2);
    }
    assert_eq!(
        diffs(b, "CHANGES a WAIT 1000"),
        [
            "-1 7 v7",
            "-1 10 v10",
            "-1 13 v13",
            "1 7 x0",
            "1 10 x1",
            "1 13 x2"
        ]
    );
    assert_eq!(counted(at), (3, 1));
    // The others' results are the same as a run of their own now.
    for s in &mut subs[2..] {
        assert_eq!(diffs(s, "CHANGES a WAIT 1000").len(), 6);
    }
    let mut all: Vec<String> = Vec::new();
    for s in &mut subs {
        run(s, "UNSUBSCRIBE a");
        all = diffs(
            s,
            "SUBSCRIBE a AS SELECT id, v FROM t WHERE g = 1 LIMIT 100",
        );
    }
    assert_eq!(all.len(), 10);
    // A table dropped ends every one of them.
    run(&mut w, "DROP TABLE t");
    for s in &mut subs {
        assert_eq!(
            s.execute("CHANGES a WAIT 1000")
                .unwrap_err()
                .code
                .to_string(),
            "42P01"
        );
    }
}

#[test]
fn other_identities_settings_or_parameters_run_their_own() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut admin = Session::new(kv.clone());
    run(
        &mut admin,
        "CREATE TABLE notes (id int PRIMARY KEY, owner text, body text); \
         CREATE USER ann; CREATE USER bob; \
         GRANT SELECT ON notes TO ann; GRANT SELECT ON notes TO bob; \
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY own ON notes USING (owner = current_user OR owner = current_setting('app.also')); \
         INSERT INTO notes VALUES (1, 'ann', 'a1'), (2, 'bob', 'b1'), (3, 'eve', 'e1')",
    );
    let session = |user: &str, also: &str| {
        let mut s = Session::new(kv.clone());
        s.login(user).unwrap();
        run(&mut s, &format!("SET app.also = '{also}'"));
        s
    };
    let q = "SUBSCRIBE mine AS SELECT body FROM notes LIMIT 100";
    // Ann twice alike (shared), ann seeing eve's too, bob.
    let mut ann = session("ann", "none");
    let mut ann2 = session("ann", "none");
    let mut ann_eve = session("ann", "eve");
    let mut bob = session("bob", "none");
    assert_eq!(diffs(&mut ann, q), ["1 a1"]);
    assert_eq!(diffs(&mut ann2, q), ["1 a1"]);
    assert_eq!(diffs(&mut ann_eve, q), ["1 a1", "1 e1"]);
    assert_eq!(diffs(&mut bob, q), ["1 b1"]);
    let at = now();
    run(
        &mut admin,
        "INSERT INTO notes VALUES (4, 'ann', 'a2'), (5, 'bob', 'b2'), (6, 'eve', 'e2')",
    );
    assert_eq!(diffs(&mut ann, "CHANGES mine WAIT 1000"), ["1 a2"]);
    assert_eq!(diffs(&mut ann2, "CHANGES mine WAIT 1000"), ["1 a2"]);
    assert_eq!(
        diffs(&mut ann_eve, "CHANGES mine WAIT 1000"),
        ["1 a2", "1 e2"]
    );
    assert_eq!(diffs(&mut bob, "CHANGES mine WAIT 1000"), ["1 b2"]);
    assert_eq!(counted(at), (3, 1));

    // Parameters: the same text, other values, runs of their own.
    let stmt = parse("SUBSCRIBE p AS SELECT id FROM notes WHERE id > $1 LIMIT 100")
        .unwrap()
        .remove(0);
    let mut x = Session::new(kv.clone());
    let mut y = Session::new(kv.clone());
    x.run(&stmt, &[Value::Int(4)]).unwrap();
    y.run(&stmt, &[Value::Int(5)]).unwrap();
    let at = now();
    run(&mut admin, "INSERT INTO notes VALUES (7, 'ann', 'a3')");
    assert_eq!(diffs(&mut x, "CHANGES p WAIT 1000"), ["1 7"]);
    assert_eq!(diffs(&mut y, "CHANGES p WAIT 1000"), ["1 7"]);
    assert_eq!(counted(at), (2, 0));
}

/// Subscribers waiting on one commit together, on threads of their own:
/// one run, each the commit's batch.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn subscribers_woken_together_take_one_run() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let kv = db();
    let mut w = Session::new(kv.clone());
    run(
        &mut w,
        "CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t VALUES (1, 'a')",
    );
    let at = now();
    let ready = Arc::new(std::sync::Barrier::new(9));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let kv = kv.clone();
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                let mut s = Session::new(kv);
                run(&mut s, "SUBSCRIBE a AS SELECT id, v FROM t LIMIT 100");
                ready.wait();
                let mut got = Vec::new();
                while got.is_empty() {
                    got = diffs(&mut s, "CHANGES a WAIT 5000");
                }
                got
            })
        })
        .collect();
    ready.wait();
    run(&mut w, "UPDATE t SET v = 'b' WHERE id = 1");
    for t in threads {
        assert_eq!(t.join().unwrap(), ["-1 1 a", "1 1 b"]);
    }
    let (runs, shared) = counted(at);
    // Eight first results, then one run the eight share.
    assert_eq!((runs, shared), (9, 7));
}
