// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Runs the test kit's scripts (`nucleus_testkit::core_scripts`) against a
//! fresh database each (PLAN.md §M9 "done when").

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::Session;
use nucleus_testkit::slt::{Cell, Connection, Local, LocalBatches, SqlError, run_script};

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

/// The test kit's scripts, each against a fresh database (`SLT=<name>`
/// picks some).
#[test]
fn sqllogictest_scripts() {
    scripts_with(None);
}

/// The scripts again a row at a time (the vectorized executor off): the
/// same results (PLAN.md §M14.20).
#[test]
fn sqllogictest_scripts_row_at_a_time() {
    scripts_with(Some(0));
}

/// The scripts again in batches of three rows: batch boundaries everywhere.
#[test]
fn sqllogictest_scripts_in_small_batches() {
    scripts_with(Some(3));
}

/// The scripts again with results taken as batches of columns (as a
/// columnar result takes them), in batches of three rows.
#[test]
fn sqllogictest_scripts_into_batches() {
    scripts_into(Some(3), true, None);
}

/// The scripts again with every table in the LSM tree (PLAN.md §M14.28
/// L3): the same results — a second engine is trusted once every test
/// has run on it.
#[test]
fn sqllogictest_scripts_on_lsm_tables() {
    scripts_into(None, false, Some("lsm"));
}

/// The scripts again through the ranged KV (PLAN.md §M18 S1), its ranges
/// split at a key a commit wrote after about a third of the commits and
/// merged after a tenth — ranges of a few keys, changing under the
/// sessions' open transactions: the same results.
#[test]
fn sqllogictest_scripts_on_changing_ranges() {
    let made = std::cell::RefCell::new(Vec::new());
    run_scripts(None, false, None, |i| {
        let r = Arc::new(
            nucleus_range::Ranged::with_chaos(db(), i, 300, 100)
                .map(|r| r.with_layout(nucleus_sql::ranges::layout()))
                .unwrap(),
        );
        made.borrow_mut()
            .push((Arc::clone(r.store()), Arc::clone(r.router())));
        r
    });
    let (splits, merges, refused) = made.borrow().iter().fold((0, 0, 0), |a, (s, r)| {
        // The records as memory holds them, no range starting inside a
        // unit (a row's chunks, a segment's columns).
        s.check().unwrap();
        let (x, y) = s.made();
        (a.0 + x, a.1 + y, a.2 + r.refused())
    });
    eprintln!("{splits} splits, {merges} merges, {refused} parts refused and cut again");
    if std::env::var("SLT").is_err() {
        assert!(
            splits > 300 && merges > 100 && refused > 100,
            "{splits} splits, {merges} merges, {refused} refused"
        );
    }
}

/// A session whose results name the schema `apart` as `public` is: not.
struct Apart(Local);

impl Connection for Apart {
    fn run(&mut self, sql: &str) -> Result<Option<Vec<Vec<Cell>>>, SqlError> {
        let mut out = self.0.run(sql)?;
        for cell in out.iter_mut().flatten().flatten().flatten() {
            assert!(!cell.contains('\u{1F}'), "{sql}: {cell:?}");
            *cell = cell.replace("apart.", "");
        }
        Ok(out)
    }
}

/// The scripts again in a schema of their own, found by the session's
/// `search_path` (PLAN.md §M30 A3): what a script makes and reads there is
/// what it would be in `public`.
#[test]
fn sqllogictest_scripts_in_a_schema() {
    // (Of the path itself, and one that discards it.)
    let of_the_path = ["107_read_only", "110_schemas"];
    let mut failures = Vec::new();
    for (name, script) in nucleus_testkit::core_scripts() {
        if !nucleus_testkit::picked(name) || of_the_path.iter().any(|s| name.starts_with(s)) {
            continue;
        }
        let script = script
            .replace("public.", "")
            .replace("SCHEMA public", "SCHEMA apart");
        let db = db();
        Session::new(Arc::clone(&db))
            .execute("CREATE SCHEMA apart; GRANT USAGE ON SCHEMA apart TO PUBLIC")
            .unwrap();
        let mut connect = || -> Box<dyn Connection> {
            let mut s = Session::new(Arc::clone(&db));
            s.execute("SET search_path TO apart").unwrap();
            Box::new(Apart(Local(s)))
        };
        failures.extend(run_script(&script, name, &mut connect));
    }
    // What is another's there on purpose: a message and a plan name the
    // schema; a graph in one needs CREATE on it (in `public` none is).
    failures.retain(|f| {
        ![
            "31_privileges.slt:70:",
            "39_index_advice.slt:53:",
            "86_property_graphs.slt:3",
        ]
        .iter()
        .any(|known| f.starts_with(known))
    });
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn scripts_with(batch: Option<usize>) {
    scripts_into(batch, false, None);
}

fn scripts_into(batch: Option<usize>, batches: bool, engine: Option<&str>) {
    run_scripts(batch, batches, engine, |_| db());
}

fn run_scripts(
    batch: Option<usize>,
    batches: bool,
    engine: Option<&str>,
    make: impl Fn(u64) -> Arc<dyn Kv>,
) {
    let mut failures = Vec::new();
    let mut ran = 0;
    for (name, script) in nucleus_testkit::core_scripts() {
        if !nucleus_testkit::picked(name) {
            continue;
        }
        let db = make(ran);
        let mut connect = || -> Box<dyn Connection> {
            let mut s = Session::new(Arc::clone(&db));
            if let Some(n) = batch {
                s.execute(&format!("SET batch_size = {n}")).unwrap();
            }
            if let Some(e) = engine {
                s.execute(&format!("SET default_table_engine = {e}"))
                    .unwrap();
            }
            if batches {
                Box::new(LocalBatches(s))
            } else {
                Box::new(Local(s))
            }
        };
        failures.extend(run_script(script, name, &mut connect));
        ran += 1;
    }
    assert!(ran > 0 || std::env::var("SLT").is_ok(), "no scripts found");
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// The scripts again on an encrypted database (PLAN.md §M14.30 "done
/// when"): the same results — a custody model (a managed keyring, the
/// user's key, a KMS) differs only in where the root comes from, and every
/// one of them opens the database under a data key as this does.  After
/// each script a row planted in a table of its own is in none of the
/// database's files.
#[test]
fn sqllogictest_scripts_encrypted() {
    use nucleus_kv::PageCipher;
    use nucleus_platform::Platform;
    fn files(p: &SimPlatform, dir: &Path, out: &mut Vec<u8>) {
        for name in p.fs().list_dir(dir).unwrap() {
            let path = dir.join(&name);
            if p.fs().list_dir(&path).is_ok() {
                files(p, &path, out);
                continue;
            }
            let f = p
                .fs()
                .open(&path, nucleus_platform::OpenMode::ReadOnly)
                .unwrap();
            let mut bytes = vec![0u8; f.size().unwrap() as usize];
            f.read_exact_at(&mut bytes, 0).unwrap();
            out.extend(bytes);
        }
    }
    let mut failures = Vec::new();
    let mut ran = 0;
    for (i, (name, script)) in nucleus_testkit::core_scripts().iter().enumerate() {
        if !nucleus_testkit::picked(name) {
            continue;
        }
        let p = Arc::new(SimPlatform::new(1));
        let db: Arc<dyn Kv> = Arc::new(
            Database::open_on(
                p.clone(),
                Path::new("/db"),
                Options {
                    encryption_key: Some(PageCipher::new([9; 32])),
                    ..Options::default()
                },
            )
            .unwrap(),
        );
        let mut connect =
            || -> Box<dyn Connection> { Box::new(Local(Session::new(Arc::clone(&db)))) };
        failures.extend(run_script(script, name, &mut connect));
        let needle = format!("slt-planted-{i}-c41e");
        let mut s = Session::new(Arc::clone(&db));
        s.execute(&format!(
            "CREATE TABLE slt_planted_c41e (t TEXT); INSERT INTO slt_planted_c41e VALUES ('{needle}')"
        ))
        .unwrap();
        let mut all = Vec::new();
        files(&p, Path::new("/db"), &mut all);
        if all.windows(needle.len()).any(|w| w == needle.as_bytes()) {
            failures.push(format!("{name}: a planted value in the clear on disk"));
        }
        ran += 1;
    }
    assert!(ran > 0 || std::env::var("SLT").is_ok(), "no scripts found");
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// `now()` reads the database's clock — under the simulation, the simulated
/// one (PLAN.md principle 4) — and stays fixed within a transaction.
#[test]
fn now_is_the_simulated_clock() {
    let sim = Arc::new(SimPlatform::new(1));
    let db: Arc<dyn Kv> =
        Arc::new(Database::open_on(sim.clone(), Path::new("/db"), Options::default()).unwrap());
    let mut s = Session::new(db);
    let one = |s: &mut Session, sql: &str| match s.execute(sql).unwrap().pop() {
        Some(nucleus_sql::Output::Rows { rows, .. }) => rows[0][0].render(),
        other => panic!("{other:?}"),
    };
    assert_eq!(one(&mut s, "SELECT now()::text"), "2026-01-01 00:00:00+00");
    s.execute("BEGIN").unwrap();
    sim.sim_clock().advance(std::time::Duration::from_secs(90));
    assert_eq!(one(&mut s, "SELECT now()::text"), "2026-01-01 00:01:30+00");
    sim.sim_clock().advance(std::time::Duration::from_secs(30));
    assert_eq!(one(&mut s, "SELECT now()::text"), "2026-01-01 00:01:30+00");
    assert_eq!(
        one(&mut s, "SELECT clock_timestamp()::text"),
        "2026-01-01 00:02:00+00"
    );
    s.execute("COMMIT").unwrap();
}

/// Without pg-compat (a module, `modules/pg-compat`) a session has no
/// PostgreSQL catalog or functions (PLAN.md principle 11).
#[test]
fn no_postgresql_without_pg_compat() {
    let mut s = Session::new(db());
    for (sql, code) in [
        ("SELECT * FROM pg_catalog.pg_class", "42P01"),
        ("SELECT * FROM pg_class", "42P01"),
        ("SELECT * FROM information_schema.tables", "42P01"),
        ("SELECT pg_typeof(1)", "42883"),
        ("SELECT pg_backend_pid()", "42883"),
        ("SELECT 'x'::regclass", "42704"),
    ] {
        assert_eq!(s.execute(sql).unwrap_err().code, code, "{sql}");
    }
    let names = |s: &mut Session| match s
        .execute("SELECT name FROM nc_catalog.schemas ORDER BY name")
        .unwrap()
        .pop()
    {
        Some(nucleus_sql::Output::Rows { rows, .. }) => {
            rows.iter().map(|r| r[0].render()).collect::<Vec<_>>()
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(names(&mut s), ["nc_catalog", "public"]);
}
