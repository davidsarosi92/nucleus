// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Where administrators log in from (`superuser_from`, PLAN.md §M30 A11).

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::access::Context;
use nucleus_sql::{Result, Session};

fn enter(kv: &Arc<dyn Kv>, user: &str, from: Option<&str>) -> Result<Session> {
    let mut s = Session::new(Arc::clone(kv));
    s.login(user)?;
    s.admit(Context {
        client_addr: from.map(|a| a.parse().unwrap()),
        front_end: "ncp".into(),
        auth_method: "password".into(),
        ..Context::default()
    })?;
    Ok(s)
}

fn code(r: Result<Session>) -> &'static str {
    r.map_or_else(|e| e.code, |_| "in")
}

#[test]
fn administrators_from_where_the_setting_says() {
    let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
    let mut local = Session::new(Arc::clone(&kv));
    for text in [
        "CREATE ROLE root SUPERUSER LOGIN PASSWORD 'p'",
        "CREATE ROLE ann LOGIN PASSWORD 'p'",
        "GRANT root TO ann",
        "CREATE ROLE follower LOGIN REPLICATION PASSWORD 'p'",
    ] {
        local.execute(text).unwrap();
    }
    let far = Some("203.0.113.9");
    // From anywhere, as before the setting.
    assert_eq!(code(enter(&kv, "root", far)), "in");

    local
        .execute("ALTER DATABASE nucleus SET superuser_from = 'local'")
        .unwrap();
    assert_eq!(code(enter(&kv, "root", far)), "28000");
    for here in [None, Some("127.0.0.1"), Some("::1")] {
        assert_eq!(code(enter(&kv, "root", here)), "in", "{here:?}");
    }
    let e = enter(&kv, "root", far).err().unwrap();
    assert!(
        e.hint
            .as_deref()
            .is_some_and(|h| h.contains("superuser_from") && h.contains("203.0.113.9/32")),
        "{e:?}"
    );
    // Others as before; none becomes an administrator from there.
    let mut ann = enter(&kv, "ann", far).unwrap();
    assert_eq!(ann.execute("SET ROLE root").unwrap_err().code, "42501");
    enter(&kv, "ann", None)
        .unwrap()
        .execute("SET ROLE root")
        .unwrap();
    // A replica's login is no administrator's: from anywhere.
    let follower = enter(&kv, "follower", far).unwrap();
    assert!(follower.may_replicate().unwrap() && !follower.who().superuser);
    assert!(!ann.may_replicate().unwrap());

    // Networks besides; not one that shuts out who sets it.
    local
        .execute("ALTER DATABASE nucleus SET superuser_from = '203.0.113.0/24'")
        .unwrap();
    let mut root = enter(&kv, "root", far).unwrap();
    assert_eq!(code(enter(&kv, "root", Some("198.51.100.1"))), "28000");
    assert_eq!(
        root.execute("ALTER DATABASE nucleus SET superuser_from = 'local'")
            .unwrap_err()
            .code,
        "55000"
    );
    root.execute("ALTER DATABASE nucleus SET superuser_from = 'any'")
        .unwrap();
    assert_eq!(code(enter(&kv, "root", Some("198.51.100.1"))), "in");
}

/// Only an administrator gives `REPLICATION`: it reads past every grant.
#[test]
fn replication_is_an_administrators_to_give() {
    let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
    let mut local = Session::new(Arc::clone(&kv));
    local
        .execute("CREATE ROLE root SUPERUSER LOGIN PASSWORD 'p'")
        .unwrap();
    local
        .execute("CREATE ROLE clerk LOGIN CREATEROLE PASSWORD 'p'")
        .unwrap();
    let mut clerk = enter(&kv, "clerk", None).unwrap();
    assert_eq!(
        clerk
            .execute("CREATE ROLE f LOGIN REPLICATION")
            .unwrap_err()
            .code,
        "42501"
    );
}
