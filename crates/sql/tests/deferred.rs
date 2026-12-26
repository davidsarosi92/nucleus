// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Deferrable and unvalidated constraints (PLAN.md §M30 A4) beyond what
//! the scripts say (`111_deferred_keys.slt`): two transactions at once, a
//! model of random transactions, validation while others write, a crash
//! and a reopening, the schema as SQL and its difference.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::harness;
use nucleus_platform::sim::{CrashMode, Faults, SimPlatform};
use nucleus_sql::schema_diff::between;
use nucleus_sql::{Error, Output, Session};
use nucleus_testkit::laws::Gen;

fn open(p: &Arc<SimPlatform>) -> Arc<dyn Kv> {
    Arc::new(Database::open_on(p.clone(), Path::new("/db"), Options::default()).unwrap())
}

fn db() -> Arc<dyn Kv> {
    open(&Arc::new(SimPlatform::new(1)))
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

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {}", e.code, e.message))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.render()).collect::<Vec<_>>().join("|"))
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn consistent(kv: &Arc<dyn Kv>, s: &Session, what: &str) {
    let txn = kv.begin(nucleus_kv::TxnOptions::read_only()).unwrap();
    let problems = nucleus_sql::check::check(&*txn, s.registry()).unwrap();
    assert!(problems.is_empty(), "{what}: {problems:?}");
}

const PAIR: &str = "CREATE TABLE p (id INT PRIMARY KEY); \
     CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p DEFERRABLE INITIALLY DEFERRED); \
     INSERT INTO p VALUES (1), (2)";

/// The parent deleted in one transaction, a child of it inserted in the
/// other: whichever defers, whichever commits first, at either level, one
/// alone commits.
#[test]
fn a_parent_deleted_and_its_child_inserted_do_not_both_commit() {
    let modes = ["DEFERRED", "IMMEDIATE"];
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        for deletes in modes {
            for inserts in modes {
                for delete_first in [true, false] {
                    let kv = db();
                    let mut a = Session::new(Arc::clone(&kv));
                    let mut b = Session::new(Arc::clone(&kv));
                    run(&mut a, PAIR);
                    // (A child of its own, deleted with the parent.)
                    run(&mut a, "INSERT INTO c VALUES (7, 1)");
                    run(&mut a, &format!("BEGIN ISOLATION LEVEL {level}"));
                    run(&mut b, &format!("BEGIN ISOLATION LEVEL {level}"));
                    run(&mut a, &format!("SET CONSTRAINTS ALL {deletes}"));
                    run(&mut b, &format!("SET CONSTRAINTS ALL {inserts}"));
                    if deletes == "DEFERRED" {
                        run(&mut a, "DELETE FROM p WHERE id = 1");
                        run(&mut a, "DELETE FROM c WHERE id = 7");
                    } else {
                        run(&mut a, "DELETE FROM c WHERE id = 7");
                        run(&mut a, "DELETE FROM p WHERE id = 1");
                    }
                    run(&mut b, "INSERT INTO c VALUES (8, 1)");
                    let (first, second) = if delete_first {
                        (code(&mut a, "COMMIT"), code(&mut b, "COMMIT"))
                    } else {
                        (code(&mut b, "COMMIT"), code(&mut a, "COMMIT"))
                    };
                    let what = format!("{level} {deletes} {inserts} {delete_first}");
                    assert_eq!((first.as_str(), second.as_str()), ("ok", "40001"), "{what}");
                    consistent(&kv, &a, &what);
                }
            }
        }
    }
}

/// A child whose missing parent another transaction inserts meanwhile:
/// not there in its snapshot, so its commit fails; run again, it passes.
#[test]
fn a_parent_another_inserts_is_seen_by_the_next_try() {
    let kv = db();
    let mut a = Session::new(Arc::clone(&kv));
    let mut b = Session::new(Arc::clone(&kv));
    run(&mut a, PAIR);
    run(&mut a, "BEGIN; INSERT INTO c VALUES (1, 5)");
    run(&mut b, "INSERT INTO p VALUES (5)");
    let failed = code(&mut a, "COMMIT");
    assert!(["23503", "40001"].contains(&failed.as_str()), "{failed}");
    run(&mut a, "BEGIN; INSERT INTO c VALUES (1, 5); COMMIT");
    consistent(&kv, &a, "after");
}

/// Random transactions over two tables that reference each other, with
/// savepoints and `SET CONSTRAINTS`, against what their rows say at the
/// end: a commit passes exactly when no key is broken.
#[test]
fn random_transactions_commit_exactly_when_whole() {
    let (mut passed, mut failed) = (0, 0);
    harness::run("deferred_model", 150, |seed| {
        let mut rng = Gen::new(seed);
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        run(
            &mut s,
            "CREATE TABLE a (id INT PRIMARY KEY, b INT); \
             CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a DEFERRABLE INITIALLY DEFERRED); \
             ALTER TABLE a ADD CONSTRAINT to_b FOREIGN KEY (b) REFERENCES b DEFERRABLE INITIALLY DEFERRED; \
             CREATE INDEX ON b (a)",
        );
        const BROKEN: &str = "SELECT count(*) FROM (\
             SELECT 1 FROM a WHERE b IS NOT NULL AND NOT EXISTS (SELECT 1 FROM b x WHERE x.id = a.b) \
             UNION ALL \
             SELECT 1 FROM b WHERE a IS NOT NULL AND NOT EXISTS (SELECT 1 FROM a x WHERE x.id = b.a)) t";
        for _ in 0..12 {
            run(&mut s, "BEGIN");
            let mut depth = 0;
            for _ in 0..rng.below(14) + 1 {
                let (t, o) = if rng.below(2) == 0 {
                    ("a", "b")
                } else {
                    ("b", "a")
                };
                let (i, j) = (rng.below(6), rng.below(6));
                let sql = match rng.below(12) {
                    0..=3 => format!(
                        "INSERT INTO {t} VALUES ({i}, {j}) ON CONFLICT (id) DO UPDATE SET {o} = {j}"
                    ),
                    4 | 5 => format!("DELETE FROM {t} WHERE id = {i}"),
                    6 => format!("UPDATE {t} SET {o} = NULL WHERE id = {i}"),
                    7 => format!("UPDATE {t} SET id = id + 6 WHERE id = {i}"),
                    8 => {
                        depth += 1;
                        format!("SAVEPOINT s{depth}")
                    }
                    9 if depth > 0 => format!("ROLLBACK TO s{depth}"),
                    10 if depth > 0 => {
                        depth -= 1;
                        format!("RELEASE s{}", depth + 1)
                    }
                    11 => {
                        // Passes exactly when nothing is broken.
                        let whole = rows(&mut s, BROKEN) == ["0"];
                        run(&mut s, "SAVEPOINT probe");
                        let r = code(&mut s, "SET CONSTRAINTS ALL IMMEDIATE");
                        assert_eq!(r, if whole { "ok" } else { "23503" }, "seed {seed}");
                        "ROLLBACK TO probe; RELEASE probe".into()
                    }
                    _ => continue,
                };
                let r = code(&mut s, &sql);
                // (`id + 6` may be there.)
                if r == "23505" {
                    break;
                }
                assert_eq!(r, "ok", "seed {seed}: {sql}");
            }
            let end = if code(&mut s, "SELECT 1") != "ok" {
                run(&mut s, "ROLLBACK");
                continue;
            } else if rows(&mut s, BROKEN) == ["0"] {
                passed += 1;
                "ok"
            } else {
                failed += 1;
                "23503"
            };
            assert_eq!(code(&mut s, "COMMIT"), end, "seed {seed}");
            consistent(&kv, &s, &format!("seed {seed}"));
        }
    });
    assert!(passed > 0 && failed > 0, "{passed} passed, {failed} failed");
}

fn validate(
    kv: &Arc<dyn Kv>,
    s: &Session,
    name: &str,
    between: &mut dyn FnMut() -> Result<(), Error>,
) -> Result<(), Error> {
    nucleus_sql::fk::validate_alone(kv, s.registry(), "old", name, between)
}

const OLD: &str = "CREATE TABLE p (id INT PRIMARY KEY); \
     CREATE TABLE old (id INT PRIMARY KEY, p INT, n INT); \
     INSERT INTO p SELECT i FROM generate_series(1, 50) i; \
     INSERT INTO old SELECT i, i % 50 + 1, i FROM generate_series(1, 500) i; \
     ALTER TABLE old ADD CONSTRAINT fk FOREIGN KEY (p) REFERENCES p NOT VALID; \
     ALTER TABLE old ADD CONSTRAINT ck CHECK (n > 0) NOT VALID";

/// `VALIDATE CONSTRAINT` while others write: they are not held up, what
/// they write obeys the constraint, and a write to every row does not
/// make it fail.
#[test]
fn validated_while_others_write() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    let mut w = Session::new(Arc::clone(&kv));
    run(&mut s, OLD);
    for name in ["fk", "ck"] {
        validate(&kv, &s, name, &mut || {
            run(&mut w, "UPDATE old SET n = n + 1, p = p % 50 + 1");
            assert_eq!(code(&mut w, "INSERT INTO old VALUES (0, 99, 1)"), "23503");
            assert_eq!(code(&mut w, "INSERT INTO old VALUES (0, 1, 0)"), "23514");
            assert_eq!(code(&mut w, "DELETE FROM p WHERE id = 3"), "23503");
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, is_validated FROM nc_catalog.constraints WHERE table_name = 'old' ORDER BY name"
        ),
        ["ck|t", "fk|t", "old_pkey|t"]
    );
    consistent(&kv, &s, "after");
}

/// The constraint dropped, or made another, while its rows are checked.
#[test]
fn a_constraint_changed_while_it_is_validated() {
    for change in [
        "ALTER TABLE old DROP CONSTRAINT ck",
        "ALTER TABLE old DROP CONSTRAINT ck; ALTER TABLE old ADD CONSTRAINT ck CHECK (n > 5) NOT VALID",
        "DROP TABLE old; CREATE TABLE old (n INT); INSERT INTO old VALUES (-1); \
         ALTER TABLE old ADD CONSTRAINT ck CHECK (n > 0) NOT VALID",
    ] {
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        run(&mut s, OLD);
        let mut w = Session::new(Arc::clone(&kv));
        let r = validate(&kv, &s, "ck", &mut || {
            run(&mut w, change);
            Ok(())
        });
        assert_eq!(r.unwrap_err().code, "55006", "{change}");
        let left = rows(
            &mut s,
            "SELECT count(*) FROM nc_catalog.constraints WHERE name = 'ck' AND is_validated",
        );
        assert_eq!(left, ["0"], "{change}");
    }
}

/// `VALIDATE` needs what other changes of the table need, and is audited
/// refused where nothing may be written.
#[test]
fn validated_by_its_owner_alone() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, OLD);
    run(
        &mut s,
        "CREATE ROLE reader; GRANT ALL ON old TO reader; SET ROLE reader",
    );
    assert_eq!(
        code(&mut s, "ALTER TABLE old VALIDATE CONSTRAINT fk"),
        "42501"
    );
    run(&mut s, "RESET ROLE; SET default_transaction_read_only = on");
    assert_eq!(
        code(&mut s, "ALTER TABLE old VALIDATE CONSTRAINT fk"),
        "25006"
    );
    run(&mut s, "SET default_transaction_read_only = off");
    run(&mut s, "ALTER TABLE old VALIDATE CONSTRAINT fk");
}

/// The rows a constraint not validated leaves are no corruption, and what
/// it says is kept over a reopening.
#[test]
fn kept_over_a_reopening() {
    let p = Arc::new(SimPlatform::new(1));
    let shown = "SELECT name, definition, is_validated, is_deferrable, is_deferred \
                 FROM nc_catalog.constraints WHERE kind IN ('foreign key', 'check') ORDER BY name";
    let want = [
        "c_ck|CHECK (p > 5) NOT VALID|f|f|f",
        "c_new|FOREIGN KEY (p) REFERENCES p(id) DEFERRABLE NOT VALID|f|t|f",
        "c_p_fkey|FOREIGN KEY (p) REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED|t|t|t",
    ];
    {
        let kv = open(&p);
        let mut s = Session::new(Arc::clone(&kv));
        run(&mut s, PAIR);
        run(
            &mut s,
            "INSERT INTO c VALUES (1, 1); \
             ALTER TABLE c ADD CONSTRAINT c_ck CHECK (p > 5) NOT VALID; \
             ALTER TABLE c ADD CONSTRAINT c_new FOREIGN KEY (p) REFERENCES p DEFERRABLE NOT VALID; \
             CREATE INDEX c_partial ON c (p) WHERE p > 0",
        );
        assert_eq!(rows(&mut s, shown), want);
        consistent(&kv, &s, "before");
    }
    let kv = open(&p);
    let mut s = Session::new(Arc::clone(&kv));
    assert_eq!(rows(&mut s, shown), want);
    assert_eq!(
        rows(
            &mut s,
            "SELECT predicate FROM nc_catalog.indexes WHERE name = 'c_partial'"
        ),
        ["p > 0"]
    );
    run(
        &mut s,
        "BEGIN; SET CONSTRAINTS ALL DEFERRED; INSERT INTO c VALUES (2, 9); INSERT INTO p VALUES (9); COMMIT",
    );
    // Renamed and dropped, the check is told by its new name, then not.
    run(&mut s, "ALTER TABLE c RENAME CONSTRAINT c_ck TO c_ck2");
    assert_eq!(
        rows(&mut s, shown)[0],
        "c_ck2|CHECK (p > 5) NOT VALID|f|f|f"
    );
    run(
        &mut s,
        "ALTER TABLE c DROP CONSTRAINT c_ck2; ALTER TABLE c ADD CONSTRAINT c_ck2 CHECK (p > 0)",
    );
    assert_eq!(rows(&mut s, shown)[0], "c_ck2|CHECK (p > 0)|t|f|f");
}

/// A crash anywhere in transactions whose keys wait: none is there in
/// part.
#[test]
fn a_crash_leaves_no_broken_key() {
    let work = |p: &Arc<SimPlatform>| -> Option<()> {
        let db = Database::open_on(p.clone(), Path::new("/db"), Options::default()).ok()?;
        let mut s = Session::new(Arc::new(db) as Arc<dyn Kv>);
        s.execute(PAIR).ok()?;
        for i in 10..30 {
            s.execute(&format!(
                "BEGIN; INSERT INTO c VALUES ({i}, {i}); INSERT INTO p VALUES ({i}); COMMIT; \
                 BEGIN; DELETE FROM p WHERE id = {i}; DELETE FROM c WHERE p = {i} AND {i} % 2 = 0; \
                 INSERT INTO p SELECT p FROM c WHERE p = {i}; COMMIT"
            ))
            .ok()?;
        }
        Some(())
    };
    let dry = Arc::new(SimPlatform::new(3));
    work(&dry).expect("the dry run");
    let total = dry.sim_fs().op_count();
    for n in (1..=total).step_by((total / 40).max(1) as usize) {
        let p = Arc::new(SimPlatform::new(3));
        p.sim_fs().set_faults(Faults {
            crash_mode: CrashMode::DropUnsynced,
            ..Faults::default()
        });
        p.sim_fs().crash_after_ops(n);
        let _ = work(&p);
        let kv = open(&p);
        let s = Session::new(Arc::clone(&kv));
        consistent(&kv, &s, &format!("crash at op {n}"));
    }
}

/// The schema as SQL makes the same schema, and the difference of two
/// changes the one to the other.
#[test]
fn as_sql_and_as_a_difference() {
    let base = "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE c (id INT PRIMARY KEY, p INT)";
    let forms = [
        "",
        "ALTER TABLE c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p",
        "ALTER TABLE c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p NOT VALID",
        "ALTER TABLE c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p ON DELETE CASCADE INITIALLY DEFERRED NOT VALID",
        "ALTER TABLE c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p ON DELETE CASCADE INITIALLY DEFERRED",
        "ALTER TABLE c ADD CONSTRAINT k CHECK (p > 0)",
        "ALTER TABLE c ADD CONSTRAINT k CHECK (p > 0) NOT VALID",
        "ALTER TABLE c ADD CONSTRAINT k CHECK (p > 1) NOT VALID",
    ];
    let with = |more: &str| {
        let kv = db();
        let mut s = Session::new(Arc::clone(&kv));
        run(&mut s, base);
        if !more.is_empty() {
            run(&mut s, more);
        }
        kv
    };
    let schema = |kv: &Arc<dyn Kv>| {
        rows(
            &mut Session::new(Arc::clone(kv)),
            "SELECT definition FROM nc_catalog.definitions ORDER BY position",
        )
    };
    for x in forms {
        let made = db();
        let mut s = Session::new(Arc::clone(&made));
        for d in schema(&with(x)) {
            run(&mut s, &d);
        }
        assert_eq!(schema(&made), schema(&with(x)), "{x}");
        for y in forms {
            let (a, b) = (with(x), with(y));
            let d = between(&*a, &*b).unwrap();
            let mut s = Session::new(Arc::clone(&a));
            for st in &d.statements {
                run(&mut s, st);
            }
            assert_eq!(schema(&a), schema(&b), "{x} -> {y}: {:?}", d.statements);
            if x.strip_suffix(" NOT VALID") == Some(y) {
                assert_eq!(d.statements.len(), 1, "{:?}", d.statements);
                assert!(d.statements[0].contains("VALIDATE CONSTRAINT"));
            }
        }
    }
}

/// A load whose children come first, then their parents.
#[test]
fn a_load_children_first() {
    let kv = db();
    let mut s = Session::new(Arc::clone(&kv));
    run(&mut s, PAIR);
    run(
        &mut s,
        "BEGIN; INSERT INTO c SELECT i, i FROM generate_series(10, 60000) i; \
         INSERT INTO p SELECT i FROM generate_series(10, 60000) i; COMMIT",
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM c JOIN p ON p.id = c.p"),
        ["59991"]
    );
}
