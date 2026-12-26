// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A claimed database keeps an administrator who can log in (PLAN.md
//! §M30 A11): without one the server's configured credentials would be an
//! administrator's again.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::Session;

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(3)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn run(s: &mut Session, sql: &str) -> Result<(), String> {
    s.execute(sql).map(|_| ()).map_err(|e| e.code.to_string())
}

#[test]
fn the_last_one_stays() {
    let mut s = Session::new(db());
    // Unclaimed: nothing to keep.
    run(&mut s, "CREATE ROLE a SUPERUSER LOGIN").unwrap();
    run(&mut s, "DROP ROLE a").unwrap();
    run(&mut s, "CREATE ROLE a SUPERUSER LOGIN PASSWORD 'a-pw'").unwrap();
    // (One without a password cannot take its place.)
    run(&mut s, "CREATE ROLE b SUPERUSER LOGIN").unwrap();
    for sql in [
        "DROP ROLE a",
        "DROP ROLE b, a",
        "ALTER ROLE a NOSUPERUSER",
        "ALTER ROLE a NOLOGIN",
        "ALTER ROLE a PASSWORD NULL",
    ] {
        assert_eq!(run(&mut s, sql), Err("55000".into()), "{sql}");
    }
    run(&mut s, "ALTER ROLE a PASSWORD 'other'").unwrap();
    run(&mut s, "ALTER ROLE a RENAME TO c").unwrap();
    run(&mut s, "ALTER ROLE b PASSWORD 'b-pw'").unwrap();
    run(&mut s, "DROP ROLE c").unwrap();
    assert_eq!(run(&mut s, "DROP ROLE b"), Err("55000".into()));
}

/// Two sessions each demoting one of two administrators: one of them alone
/// commits.
#[test]
fn two_at_once_leave_one() {
    let db = db();
    let (mut x, mut y) = (Session::new(Arc::clone(&db)), Session::new(db));
    run(&mut x, "CREATE ROLE a SUPERUSER LOGIN PASSWORD 'a-pw'").unwrap();
    run(&mut x, "CREATE ROLE b SUPERUSER LOGIN PASSWORD 'b-pw'").unwrap();
    run(&mut x, "BEGIN").unwrap();
    run(&mut y, "BEGIN").unwrap();
    run(&mut x, "ALTER ROLE a NOSUPERUSER").unwrap();
    run(&mut y, "ALTER ROLE b NOSUPERUSER").unwrap();
    run(&mut x, "COMMIT").unwrap();
    assert_eq!(run(&mut y, "COMMIT"), Err("40001".into()));
    assert_eq!(run(&mut y, "ALTER ROLE b NOSUPERUSER"), Err("55000".into()));
}
