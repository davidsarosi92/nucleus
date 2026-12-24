// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A session's number on a cluster's node says whose it is (gh #69).
//! (A test binary of its own: the node is the process's.)

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

#[test]
fn a_sessions_number_holds_its_node() {
    nucleus_sql::sessions::set_node(Some(3));
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let mut s = Session::new(db);
    s.admit(Default::default()).unwrap();
    let mut row = |sql: &str| match s.execute(sql).unwrap().remove(0) {
        Output::Rows { mut rows, .. } => rows.remove(0),
        o => panic!("{o:?}"),
    };
    let r =
        row("SELECT nc_session_id() >> 40, node, id = nc_session_id() FROM nc_catalog.sessions");
    assert_eq!(r, [Value::Int(3), Value::Int(3), Value::Bool(true)]);
    // One of its own node that is none: nothing to stop.
    let r = row("SELECT nc_end_session((3::bigint << 40) + 999999)");
    assert_eq!(r, [Value::Bool(false)]);
    let e = s
        .execute("SELECT nc_end_session((2::bigint << 40) + 1)")
        .unwrap_err();
    assert_eq!(e.code, "22023");
    assert!(e.message.contains("node 2"), "{e}");
}
