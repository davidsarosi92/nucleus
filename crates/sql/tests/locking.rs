// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Locking reads (PLAN.md §M30 A5) beyond what the scripts say
//! (`112_locking_reads.slt`): two transactions at once, workers draining
//! a table of jobs, random transactions, sessions lost in the middle, how
//! rows are found and how much of a statement's rows is held.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session};
use nucleus_testkit::laws::Gen;

fn db() -> Arc<dyn Kv> {
    let p = Arc::new(SimPlatform::new(1));
    Arc::new(Database::open_on(p, Path::new("/db"), Options::default()).unwrap())
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message));
}

fn code(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(_) => "ok".into(),
        Err(e) => e.code.to_string(),
    }
}

/// The rows of `sql`, or its error's code.
fn tried(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
    match s.execute(sql) {
        Ok(mut out) => Ok(match out.pop().unwrap() {
            Output::Rows { rows, .. } => rows
                .iter()
                .map(|r| r.iter().map(|v| v.render()).collect::<Vec<_>>().join("|"))
                .collect(),
            other => panic!("{sql}: {other:?}"),
        }),
        Err(e) => Err(e.code.to_string()),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    tried(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn pair(setup: &str) -> (Session, Session) {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    run(&mut a, setup);
    (a, Session::new(kv))
}

const T: &str = "CREATE TABLE t (id INT PRIMARY KEY, v INT); \
     INSERT INTO t SELECT i, 0 FROM generate_series(1, 6) i";

/// Two transactions that each read a row `FOR UPDATE` and write it: the
/// same row, one fails; two rows, both commit — where the lock was on the
/// table, one of them failed too.
#[test]
fn the_rows_returned_are_held_not_the_table() {
    for (other, want) in [(1, "40001"), (2, "ok")] {
        let (mut a, mut b) = pair(T);
        for (s, id) in [(&mut a, 1), (&mut b, other)] {
            run(s, "BEGIN");
            rows(s, &format!("SELECT v FROM t WHERE id = {id} FOR UPDATE"));
        }
        run(&mut a, "UPDATE t SET v = v + 1 WHERE id = 1");
        run(&mut a, "COMMIT");
        let wrote = code(
            &mut b,
            &format!("UPDATE t SET v = v + 1 WHERE id = {other}"),
        );
        let ended = code(&mut b, "COMMIT");
        assert_eq!(
            if wrote == "ok" { ended } else { wrote },
            want,
            "row {other}"
        );
    }
}

/// A row held is a premise though it is not written: a write of another's
/// row decided by it does not commit once it changed.  With `LIMIT`, only
/// the rows returned are.
#[test]
fn a_held_row_changed_fails_the_commit() {
    for (changed, want) in [(1, "40001"), (2, "ok"), (6, "ok")] {
        let (mut a, mut b) = pair(T);
        run(&mut a, "BEGIN");
        rows(&mut a, "SELECT id FROM t ORDER BY id LIMIT 1 FOR SHARE");
        run(&mut b, &format!("UPDATE t SET v = 9 WHERE id = {changed}"));
        run(&mut a, "UPDATE t SET v = 1 WHERE id = 5");
        assert_eq!(code(&mut a, "COMMIT"), want, "row {changed}");
    }
    // Of a join, the rows of the tables named.
    for (table, want) in [("t", "40001"), ("u", "ok")] {
        let (mut a, mut b) = pair(&format!(
            "{T}; CREATE TABLE u (id INT PRIMARY KEY, v INT); INSERT INTO u VALUES (1, 0)"
        ));
        run(&mut a, "BEGIN");
        rows(&mut a, "SELECT * FROM t JOIN u USING (id) FOR UPDATE OF t");
        run(&mut b, &format!("UPDATE {table} SET v = 9 WHERE id = 1"));
        run(&mut a, "UPDATE t SET v = 1 WHERE id = 5");
        assert_eq!(code(&mut a, "COMMIT"), want, "{table}");
    }
}

/// Of a table without a primary key, of a partition, of a column table,
/// and found through an index: the row is held by its key.
#[test]
fn rows_are_held_however_they_are_stored_and_found() {
    for (what, create) in [
        ("no key", "CREATE TABLE t (id INT, v INT)"),
        (
            "an index",
            "CREATE TABLE t (id INT, v INT); CREATE INDEX i ON t (id)",
        ),
        (
            "partitions",
            "CREATE TABLE t (id INT, v INT, PRIMARY KEY (id)) PARTITION BY RANGE (id); \
             CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (3); \
             CREATE TABLE t2 PARTITION OF t FOR VALUES FROM (3) TO (10000)",
        ),
        (
            "columns",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT) WITH (storage = column)",
        ),
        (
            "both copies",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT) WITH (storage = 'row,column')",
        ),
        (
            "partitions of columns",
            "CREATE TABLE t (id INT, v INT, PRIMARY KEY (id)) PARTITION BY RANGE (id); \
             CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (3) WITH (storage = column); \
             CREATE TABLE t2 PARTITION OF t FOR VALUES FROM (3) TO (10000)",
        ),
        (
            "a text key",
            "CREATE TABLE t (id INT, v INT, k TEXT DEFAULT 'é', PRIMARY KEY (k, id))",
        ),
    ] {
        for (changed, want) in [(2, "40001"), (4, "ok")] {
            let (mut a, mut b) = pair(create);
            // (Enough that a column table keeps them in segments.)
            run(
                &mut a,
                "INSERT INTO t (id, v) SELECT i, 0 FROM generate_series(1, 6000) i",
            );
            if what == "columns" {
                let segments = "SELECT sum(rows) > 5000 FROM nc_catalog.segments";
                assert_eq!(rows(&mut a, segments), ["t"]);
            }
            run(&mut a, "BEGIN");
            assert_eq!(
                rows(&mut a, "SELECT id FROM t WHERE id = 2 FOR UPDATE"),
                ["2"],
                "{what}"
            );
            // Another passes the row over, and takes the next.
            run(&mut b, "BEGIN");
            assert_eq!(
                rows(
                    &mut b,
                    "SELECT id FROM t ORDER BY id LIMIT 2 FOR UPDATE SKIP LOCKED"
                ),
                ["1", "3"],
                "{what}"
            );
            assert_eq!(
                code(&mut b, "SELECT id FROM t WHERE id = 2 FOR UPDATE NOWAIT"),
                "55P03"
            );
            run(&mut b, "ROLLBACK");
            run(&mut b, &format!("UPDATE t SET v = 9 WHERE id = {changed}"));
            run(&mut a, "UPDATE t SET v = 1 WHERE id = 6");
            assert_eq!(code(&mut a, "COMMIT"), want, "{what}, row {changed}");
        }
    }
}

/// Who may hold a row beside whom, `SKIP LOCKED` and `NOWAIT` say alike.
#[test]
fn strengths_conflict_as_postgresqls() {
    let all = ["KEY SHARE", "SHARE", "NO KEY UPDATE", "UPDATE"];
    let conflict = ["0001", "0011", "0111", "1111"];
    let (mut a, mut b) = pair(T);
    for (i, held) in all.iter().enumerate() {
        for (j, asked) in all.iter().enumerate() {
            let taken = conflict[i].as_bytes()[j] == b'1';
            run(&mut a, "BEGIN");
            rows(&mut a, &format!("SELECT id FROM t WHERE id = 1 FOR {held}"));
            let q = format!("SELECT id FROM t WHERE id = 1 FOR {asked}");
            let skipped = rows(&mut b, &format!("{q} SKIP LOCKED")).is_empty();
            let refused = tried(&mut b, &format!("{q} NOWAIT")) == Err("55P03".into());
            assert_eq!((skipped, refused), (taken, taken), "{held} then {asked}");
            // A plain one goes on.
            assert_eq!(rows(&mut b, &q), ["1"]);
            run(&mut a, "COMMIT");
        }
    }
}

/// A claim ends with its transaction, or with the savepoint it was made
/// after; with its session, whatever it was at.
#[test]
fn a_claim_ends() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    let mut b = Session::new(Arc::clone(&kv));
    run(&mut a, T);
    let free = "SELECT id FROM t WHERE id IN (1, 2) ORDER BY id FOR UPDATE SKIP LOCKED";
    for end in ["COMMIT", "ROLLBACK"] {
        run(&mut a, "BEGIN");
        rows(&mut a, "SELECT id FROM t WHERE id = 1 FOR UPDATE");
        assert_eq!(rows(&mut b, free), ["2"]);
        run(&mut a, end);
        assert_eq!(rows(&mut b, free), ["1", "2"], "{end}");
    }
    run(&mut a, "BEGIN");
    rows(&mut a, "SELECT id FROM t WHERE id = 1 FOR UPDATE");
    run(&mut a, "SAVEPOINT s");
    rows(&mut a, "SELECT id FROM t WHERE id = 2 FOR UPDATE");
    assert!(rows(&mut b, free).is_empty());
    run(&mut a, "ROLLBACK TO s");
    assert_eq!(rows(&mut b, free), ["2"]);
    rows(&mut a, "SELECT id FROM t WHERE id = 2 FOR UPDATE");
    run(&mut a, "RELEASE s");
    assert!(rows(&mut b, free).is_empty());
    // A statement that fails keeps what the transaction holds until its end.
    assert_eq!(code(&mut a, "SELECT 1 / 0"), "22012");
    assert!(rows(&mut b, free).is_empty());
    drop(a);
    assert_eq!(rows(&mut b, free), ["1", "2"]);
    // A statement of its own holds nothing after it.
    let mut c = Session::new(kv);
    assert_eq!(rows(&mut c, free), ["1", "2"]);
}

/// A row changed since the transaction's snapshot is passed over (its
/// commit could not succeed) — by a `FOR UPDATE` that does not skip it is
/// the conflict it would be.
#[test]
fn a_row_changed_since_the_snapshot() {
    let (mut a, mut b) = pair(T);
    run(&mut a, "BEGIN");
    rows(&mut a, "SELECT count(*) FROM t");
    run(&mut b, "UPDATE t SET v = 1 WHERE id = 1");
    run(&mut b, "DELETE FROM t WHERE id = 3");
    assert_eq!(
        rows(
            &mut a,
            "SELECT id FROM t ORDER BY id LIMIT 3 FOR UPDATE SKIP LOCKED"
        ),
        ["2", "4", "5"]
    );
    run(&mut a, "UPDATE t SET v = 2 WHERE id = 2");
    run(&mut a, "COMMIT");
    run(&mut a, "BEGIN");
    rows(&mut a, "SELECT count(*) FROM t");
    run(&mut b, "UPDATE t SET v = 2 WHERE id = 1");
    assert_eq!(
        code(&mut a, "SELECT id FROM t WHERE id = 1 FOR UPDATE"),
        "40001"
    );
    run(&mut a, "ROLLBACK");
}

/// More rows held by others than a first round allows for, and rows
/// passed over between them: the `LIMIT` is filled all the same, in
/// order, and nothing is held that was not returned.
#[test]
fn a_limit_goes_on_past_the_rows_held() {
    let (mut a, mut b) = pair(
        "CREATE TABLE t (id INT PRIMARY KEY, p INT); \
         INSERT INTO t SELECT i, 5000 - i FROM generate_series(1, 5000) i",
    );
    run(&mut a, "BEGIN");
    // (Changed since `b`'s snapshot: no claim tells of these.)
    run(&mut b, "BEGIN");
    rows(&mut b, "SELECT count(*) FROM t");
    run(
        &mut a,
        "UPDATE t SET p = p WHERE id > 1500 AND id % 100 <> 0",
    );
    run(&mut a, "COMMIT");
    run(&mut a, "BEGIN");
    rows(&mut a, "SELECT id FROM t WHERE id = 5000 FOR UPDATE");
    assert_eq!(
        rows(
            &mut b,
            "SELECT id FROM t ORDER BY p LIMIT 3 OFFSET 1 FOR UPDATE SKIP LOCKED"
        ),
        ["4800", "4700", "4600"]
    );
    // (4900, skipped by the OFFSET, is held as PostgreSQL holds it.)
    assert_eq!(
        rows(
            &mut a,
            "SELECT id FROM t WHERE id % 100 = 0 AND id > 4300 ORDER BY id FOR UPDATE SKIP LOCKED"
        ),
        ["4400", "4500", "5000"]
    );
    run(&mut b, "ROLLBACK");
    // All of them asked for, past what is collected at once.
    let all = rows(
        &mut b,
        "SELECT id FROM t ORDER BY p LIMIT 20000 FOR UPDATE SKIP LOCKED",
    );
    assert_eq!(all.len(), 4997);
    assert_eq!(all[0], "4999");
}

const JOBS: &str = "CREATE TABLE jobs (id INT PRIMARY KEY, state TEXT NOT NULL, \
     priority INT NOT NULL, by_whom INT); \
     CREATE INDEX ready ON jobs (state, priority, id); \
     CREATE TABLE done (id INT PRIMARY KEY, job INT NOT NULL, worker INT NOT NULL); \
     CREATE SEQUENCE done_ids";

/// How a worker takes and finishes `n` jobs, by the libraries' statements.
#[derive(Clone, Copy, Debug)]
enum Take {
    /// One statement: `UPDATE … WHERE id IN (SELECT … SKIP LOCKED)`.
    Update,
    /// The same by a `WITH` query joined.
    With,
    /// A transaction open while the job runs, the row deleted at its end.
    Block,
}

/// Workers draining a table of jobs: each job is done exactly once, and
/// no worker meets another's (no `40001` reaches it).
fn drain(take: Take, workers: usize, jobs: usize, n: usize) {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, JOBS);
    run(
        &mut s,
        &format!(
            "INSERT INTO jobs SELECT i, 'available', i % 3, NULL FROM generate_series(1, {jobs}) i"
        ),
    );
    let conflicts = AtomicUsize::new(0);
    let until = Instant::now() + Duration::from_secs(60);
    std::thread::scope(|scope| {
        for w in 0..workers {
            let (kv, conflicts) = (Arc::clone(&kv), &conflicts);
            scope.spawn(move || {
                let mut s = Session::new(kv);
                let pick = format!(
                    "SELECT id FROM jobs WHERE state = 'available' ORDER BY priority, id \
                     LIMIT {n} FOR UPDATE SKIP LOCKED"
                );
                let mut empty = 0;
                // (Every job may be held while none is left to take.)
                while empty < 3 {
                    assert!(Instant::now() < until, "{take:?}: not drained in a minute");
                    let sql = match take {
                        Take::Update => format!(
                            "UPDATE jobs SET state = 'executing', by_whom = {w} \
                             WHERE id IN ({pick}) RETURNING id"
                        ),
                        Take::With => format!(
                            "WITH next AS ({pick}) UPDATE jobs SET state = 'executing', \
                             by_whom = {w} FROM next WHERE jobs.id = next.id RETURNING jobs.id"
                        ),
                        Take::Block => {
                            run(&mut s, "BEGIN");
                            pick.clone()
                        }
                    };
                    let got = match tried(&mut s, &sql) {
                        Ok(got) => got,
                        Err(e) => {
                            assert_eq!(e, "40001", "{sql}");
                            conflicts.fetch_add(1, Ordering::Relaxed);
                            let _ = s.execute("ROLLBACK");
                            continue;
                        }
                    };
                    empty = if got.is_empty() { empty + 1 } else { 0 };
                    let mut ok = true;
                    for id in &got {
                        ok &= code(
                            &mut s,
                            &format!("INSERT INTO done VALUES (nextval('done_ids'), {id}, {w})"),
                        ) == "ok";
                        if matches!(take, Take::Block) {
                            ok &=
                                code(&mut s, &format!("DELETE FROM jobs WHERE id = {id}")) == "ok";
                        }
                    }
                    if matches!(take, Take::Block) {
                        ok &= code(&mut s, "COMMIT") == "ok";
                    }
                    if !ok {
                        conflicts.fetch_add(1, Ordering::Relaxed);
                        let _ = s.execute("ROLLBACK");
                    }
                }
            });
        }
    });
    assert_eq!(conflicts.load(Ordering::Relaxed), 0, "{take:?}: conflicts");
    assert_eq!(
        rows(&mut s, "SELECT count(*), count(DISTINCT job) FROM done"),
        [format!("{jobs}|{jobs}")],
        "{take:?}"
    );
    let left = rows(
        &mut s,
        "SELECT count(*) FROM jobs WHERE state = 'available'",
    );
    assert_eq!(left, ["0"], "{take:?}");
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn workers_drain_a_table_of_jobs_each_once() {
    for take in [Take::Update, Take::With, Take::Block] {
        for n in [1, 7] {
            drain(take, 8, 400, n);
        }
    }
}

/// A worker's session dropped while it holds jobs: another takes them.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_lost_workers_jobs_are_taken_by_others() {
    // (Many times: a row held by a first look and not returned by the
    // second, its holder before it lost in between, met a `40001` in one
    // run of two hundred.)
    for _ in 0..if cfg!(debug_assertions) { 15 } else { 60 } {
        lose_workers();
    }
}

fn lose_workers() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, JOBS);
    run(
        &mut s,
        "INSERT INTO jobs SELECT i, 'available', 0, NULL FROM generate_series(1, 200) i",
    );
    let until = Instant::now() + Duration::from_secs(60);
    std::thread::scope(|scope| {
        for w in 0..6u64 {
            let kv = Arc::clone(&kv);
            scope.spawn(move || {
                let mut g = Gen::new(w + 1);
                let mut s = Session::new(Arc::clone(&kv));
                loop {
                    assert!(Instant::now() < until, "not drained in a minute");
                    run(&mut s, "BEGIN");
                    let got = rows(
                        &mut s,
                        "SELECT id FROM jobs WHERE state = 'available' ORDER BY id LIMIT 3 \
                         FOR UPDATE SKIP LOCKED",
                    );
                    if g.below(3) == 0 {
                        // Lost: its transaction with it.
                        s = Session::new(Arc::clone(&kv));
                        continue;
                    }
                    for id in &got {
                        run(
                            &mut s,
                            &format!("INSERT INTO done VALUES ({id}, {id}, {w})"),
                        );
                        run(
                            &mut s,
                            &format!("UPDATE jobs SET state = 'done' WHERE id = {id}"),
                        );
                    }
                    run(&mut s, "COMMIT");
                    let left = "SELECT count(*) FROM jobs WHERE state = 'available'";
                    if got.is_empty() && rows(&mut s, left) == ["0"] {
                        return;
                    }
                }
            });
        }
    });
    assert_eq!(rows(&mut s, "SELECT count(*) FROM done"), ["200"]);
}

/// What is let go of is no premise either: of a row passed over for one of
/// its tables, and after a rollback to a savepoint, another may write what
/// was looked at, and the commit goes through.
#[test]
fn a_row_let_go_of_is_no_premise() {
    let kv = db();
    let [mut a, mut b, mut c] = [0; 3].map(|_| Session::new(Arc::clone(&kv)));
    run(
        &mut a,
        "CREATE TABLE l (id INT PRIMARY KEY, r INT, v INT); CREATE TABLE r (id INT PRIMARY KEY); \
         CREATE TABLE x (n INT); INSERT INTO l VALUES (1, 1, 0), (2, 2, 0); \
         INSERT INTO r VALUES (1), (2)",
    );
    run(&mut a, "BEGIN; SELECT * FROM r WHERE id = 1 FOR UPDATE");
    let both = "SELECT l.id FROM l JOIN r ON r.id = l.r ORDER BY l.id LIMIT 2 \
                FOR UPDATE SKIP LOCKED";
    run(&mut b, "BEGIN; INSERT INTO x VALUES (1)");
    assert_eq!(rows(&mut b, both), ["2"]);
    run(&mut c, "UPDATE l SET v = 1 WHERE id = 1");
    assert_eq!(
        code(&mut c, "SELECT * FROM l WHERE id = 2 FOR UPDATE NOWAIT"),
        "55P03"
    );
    assert_eq!(code(&mut b, "COMMIT"), "ok");

    run(
        &mut b,
        "BEGIN; INSERT INTO x VALUES (2); SELECT * FROM l WHERE id = 1 FOR UPDATE; SAVEPOINT s; \
         SELECT * FROM l WHERE id = 2 FOR UPDATE; ROLLBACK TO s",
    );
    run(&mut c, "UPDATE l SET v = 2 WHERE id = 2");
    assert_eq!(code(&mut b, "COMMIT"), "ok");
    // Held before it, it is one still.
    run(
        &mut b,
        "BEGIN; INSERT INTO x VALUES (3); SELECT * FROM l WHERE id = 1 FOR UPDATE; SAVEPOINT s; \
         SELECT * FROM l WHERE id = 1 FOR UPDATE; ROLLBACK TO s",
    );
    run(&mut c, "UPDATE l SET v = 3 WHERE id = 1");
    assert_eq!(code(&mut b, "COMMIT"), "40001");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM x"), ["2"]);
}

/// Random transactions interleaved, each holding the rows it decides by:
/// what they leave is what their commits, in order, make — every held
/// row's value still what was read —, and a row is never held by two that
/// skip.
#[test]
fn random_transactions_leave_what_their_commits_make() {
    for seed in 0..40 {
        let mut g = Gen::new(seed + 1);
        let kv = db();
        let mut setup = Session::new(Arc::clone(&kv));
        run(&mut setup, T);
        let mut model: BTreeMap<u64, i64> = (1..=6).map(|i| (i, 0)).collect();
        struct One {
            s: Session,
            open: bool,
            /// Rows held, with the value read.
            held: BTreeMap<u64, i64>,
            /// … of them those another did not hold already: its claims.
            claimed: std::collections::BTreeSet<u64>,
            wrote: BTreeMap<u64, i64>,
        }
        let mut all: Vec<One> = (0..4)
            .map(|_| One {
                s: Session::new(Arc::clone(&kv)),
                open: false,
                held: BTreeMap::new(),
                claimed: Default::default(),
                wrote: BTreeMap::new(),
            })
            .collect();
        let (mut commits, mut conflicts) = (0, 0);
        for step in 0..300 {
            let i = g.below(4) as usize;
            let elsewhere: Vec<u64> = all
                .iter()
                .enumerate()
                .filter(|(j, o)| *j != i && o.open)
                .flat_map(|(_, o)| o.claimed.iter().copied())
                .collect();
            let one = &mut all[i];
            let at = format!("seed {seed}, step {step}");
            if !one.open {
                run(&mut one.s, "BEGIN");
                (one.open, one.held, one.wrote) = (true, BTreeMap::new(), BTreeMap::new());
                one.claimed.clear();
                continue;
            }
            let failed = match g.below(5) {
                0 | 1 => {
                    let (from, skip) = (1 + g.below(6), g.below(2) == 0);
                    let q = format!(
                        "SELECT id, v FROM t WHERE id >= {from} ORDER BY id LIMIT 2 FOR UPDATE{}",
                        if skip { " SKIP LOCKED" } else { "" }
                    );
                    match tried(&mut one.s, &q) {
                        Ok(got) => {
                            for r in got {
                                let (id, v) = r.split_once('|').unwrap();
                                let id: u64 = id.parse().unwrap();
                                assert!(
                                    !skip || !elsewhere.contains(&id),
                                    "{at}: {id} is another's"
                                );
                                if !elsewhere.contains(&id) {
                                    one.claimed.insert(id);
                                }
                                let v: i64 = v.parse().unwrap();
                                if !one.wrote.contains_key(&id) {
                                    one.held.insert(id, v);
                                }
                            }
                            false
                        }
                        Err(e) => {
                            assert_eq!(e, "40001", "{at}: {q}");
                            assert!(!skip, "{at}: a skipping read conflicts");
                            true
                        }
                    }
                }
                2 | 3 => {
                    // A row written by the sum of what is held.
                    let held: Vec<u64> = one.held.keys().copied().collect();
                    match held.is_empty() {
                        true => false,
                        false => {
                            let id = held[g.below(held.len() as u64) as usize];
                            let v = one.held.values().sum::<i64>() + 1;
                            let sql = format!("UPDATE t SET v = {v} WHERE id = {id}");
                            let wrote = code(&mut one.s, &sql);
                            assert!(wrote == "ok" || wrote == "40001", "{at}: {wrote}");
                            one.wrote.insert(id, v);
                            wrote != "ok"
                        }
                    }
                }
                _ => {
                    match code(&mut one.s, "COMMIT").as_str() {
                        "ok" => {
                            commits += 1;
                            for (id, v) in &one.held {
                                if !one.wrote.is_empty() {
                                    assert_eq!(model[id], *v, "{at}: {id} was held");
                                }
                            }
                            model.extend(one.wrote.iter().map(|(k, v)| (*k, *v)));
                        }
                        e => {
                            assert_eq!(e, "40001", "{at}");
                            conflicts += 1;
                        }
                    }
                    one.open = false;
                    false
                }
            };
            if failed {
                conflicts += 1;
                run(&mut one.s, "ROLLBACK");
                one.open = false;
            }
        }
        drop(all);
        let want: Vec<String> = model.iter().map(|(k, v)| format!("{k}|{v}")).collect();
        assert_eq!(
            rows(&mut setup, "SELECT id, v FROM t ORDER BY id"),
            want,
            "seed {seed}"
        );
        assert!(
            commits > 10 && conflicts > 0,
            "seed {seed}: {commits}, {conflicts}"
        );
    }
}

/// Two that decide by rows they do not write (write skew): held, one
/// fails; read only, both commit.
#[test]
fn write_skew_is_caught_on_the_rows_held() {
    for (how, want) in [(" FOR SHARE", "40001"), ("", "ok")] {
        let (mut a, mut b) = pair(T);
        for (s, id) in [(&mut a, 1), (&mut b, 2)] {
            run(s, "BEGIN");
            rows(s, &format!("SELECT v FROM t WHERE id IN (1, 2){how}"));
            run(s, &format!("UPDATE t SET v = 1 WHERE id = {id}"));
        }
        run(&mut a, "COMMIT");
        assert_eq!(code(&mut b, "COMMIT"), want, "{how}");
    }
}

/// The plan: the rows held above the limit, found as the query finds them.
#[test]
fn explain_shows_the_rows_held() {
    let (mut a, _) = pair(T);
    let plan = rows(
        &mut a,
        "EXPLAIN SELECT v FROM t WHERE id = 3 LIMIT 1 FOR UPDATE SKIP LOCKED",
    )
    .join("\n");
    assert!(
        plan.contains("Lock Rows: t FOR UPDATE SKIP LOCKED"),
        "{plan}"
    );
    assert!(plan.contains("using primary key"), "{plan}");
    let lock = plan.find("Lock Rows").unwrap();
    assert!(lock < plan.find("Limit").unwrap(), "{plan}");
}

/// Many rows held one by one, then the table whole: a change of any fails
/// the commit, on either side of the bound.
#[test]
fn a_great_many_rows_held() {
    let n = 100_500;
    for changed in [5, n - 5] {
        let (mut a, mut b) = pair("CREATE TABLE t (id INT PRIMARY KEY, v INT)");
        run(
            &mut a,
            &format!("INSERT INTO t SELECT i, 0 FROM generate_series(1, {n}) i"),
        );
        run(&mut a, "BEGIN");
        assert_eq!(rows(&mut a, "SELECT id FROM t FOR UPDATE").len(), n);
        run(&mut b, &format!("UPDATE t SET v = 1 WHERE id = {changed}"));
        run(&mut a, "UPDATE t SET v = 1 WHERE id = 50");
        assert_eq!(code(&mut a, "COMMIT"), "40001", "{changed}");
    }
}
