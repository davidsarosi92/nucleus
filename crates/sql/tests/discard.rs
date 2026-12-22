// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `DISCARD ALL`: a session left as its login left it — what a driver's
//! pool runs before it lends a connection again (0.4.6).

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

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

fn one(s: &mut Session, sql: &str) -> String {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
        .unwrap()
    {
        Output::Rows { rows, .. } => rows[0][0].render(),
        o => panic!("{o:?}"),
    }
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code(s: &mut Session, sql: &str) -> String {
    s.execute(sql).unwrap_err().code.to_string()
}

#[test]
fn discard_all_leaves_the_session_as_its_login_left_it() {
    let mut s = Session::new(db());
    run(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY); CREATE SEQUENCE q; CREATE ROLE reader",
    );
    // Unset in a fresh session.
    assert_eq!(code(&mut s, "SHOW statement_timeout"), "42704");
    // What a borrower leaves behind: settings, a default isolation, a
    // role, a live query, a sequence's value.
    run(&mut s, "SET statement_timeout = '5s'");
    run(&mut s, "SET default_transaction_isolation = 'serializable'");
    run(&mut s, "SELECT nextval('q')");
    run(&mut s, "SUBSCRIBE live AS SELECT id FROM t");
    run(&mut s, "SET ROLE reader");
    assert_eq!(one(&mut s, "SELECT current_user"), "reader");
    let Output::Command(tag) = s.execute("DISCARD ALL").unwrap().pop().unwrap() else {
        panic!("a command")
    };
    assert_eq!(tag, "DISCARD ALL");
    assert_ne!(one(&mut s, "SELECT current_user"), "reader");
    assert_eq!(code(&mut s, "SHOW statement_timeout"), "42704");
    assert_eq!(
        one(&mut s, "SHOW default_transaction_isolation"),
        "repeatable read"
    );
    // currval: not yet taken in this session.
    assert_eq!(code(&mut s, "SELECT currval('q')"), "55000");
    // The live query ended.
    assert_eq!(code(&mut s, "CHANGES live"), "42704");
    // So it is what a front end may take again.
    assert!(s.reuse());
    // The data stays, the session runs on.
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM t"),
        Value::Int(0).render()
    );
}

#[test]
fn discard_all_is_refused_in_a_transaction_block_and_alone_of_its_kind() {
    let mut s = Session::new(db());
    run(&mut s, "BEGIN");
    assert_eq!(code(&mut s, "DISCARD ALL"), "25001");
    run(&mut s, "ROLLBACK");
    for other in ["DISCARD PLANS", "DISCARD TEMP", "DISCARD SEQUENCES"] {
        assert_eq!(code(&mut s, other), "0A000", "{other}");
    }
    run(&mut s, "DISCARD ALL");
}
