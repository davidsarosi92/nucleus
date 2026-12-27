// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Several databases in one server (PLAN.md §M30 A11): who enters which,
//! that what is allowed in one is not in another, and that what was cut
//! short is cleared away.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_sql::access::Context;
use nucleus_sql::databases::{Host, Keys, Opened, named, open_all};
use nucleus_sql::secrets::{StaticKey, set_keyring};
use nucleus_sql::{Error, Output, Result, Session, Value};

/// Databases in memory, kept through a "restart" of the server.
#[derive(Default)]
struct Memory {
    stores: Mutex<BTreeMap<u64, Arc<dyn Kv>>>,
    fails: Mutex<bool>,
}

fn memory() -> Arc<dyn Kv> {
    Arc::new(Database::open_in_memory(Options::in_memory()).unwrap())
}

impl Host for Memory {
    fn open(&self, id: u64, new: bool) -> Result<Opened> {
        if *self.fails.lock().unwrap() {
            return Err(Error::internal("the disk is full"));
        }
        let mut all = self.stores.lock().unwrap();
        if new {
            all.insert(id, memory());
        }
        all.get(&id)
            .cloned()
            .map(|kv| Opened {
                kv,
                keys: Keys {
                    secrets: Some(Arc::new(StaticKey([id as u8; 32]))),
                    ..Keys::default()
                },
            })
            .ok_or_else(|| Error::internal("no such files"))
    }

    fn remove(&self, id: u64) -> Result<()> {
        self.stores.lock().unwrap().remove(&id);
        Ok(())
    }
}

struct Server {
    home: Arc<dyn Kv>,
    host: Arc<Memory>,
}

/// A server with an administrator `root`, and roles `ann` and `bob`.
fn server() -> Server {
    let s = Server {
        home: memory(),
        host: Arc::default(),
    };
    s.start();
    let mut root = Session::new(s.home.clone());
    run(
        &mut root,
        "CREATE ROLE root SUPERUSER LOGIN PASSWORD 'x'; CREATE ROLE ann LOGIN; \
         CREATE ROLE bob LOGIN",
    );
    s
}

impl Server {
    fn start(&self) -> Vec<(String, Error)> {
        open_all(&self.home, self.host.clone()).unwrap()
    }

    /// `user`'s login to `database`, as a front end's.
    fn login(&self, user: &str, database: &str) -> Result<Session> {
        let kv = match database {
            "nucleus" => self.home.clone(),
            d => named(&self.home, d)?.ok_or_else(|| nucleus_sql::databases::unknown(d))?,
        };
        let mut s = Session::new(kv);
        s.login(user)?;
        s.admit(Context::default())?;
        Ok(s)
    }

    fn enter(&self, user: &str, database: &str) -> Session {
        self.login(user, database)
            .unwrap_or_else(|e| panic!("{user} to {database}: {e:?}"))
    }

    fn refused(&self, user: &str, database: &str) -> Error {
        match self.login(user, database) {
            Ok(_) => panic!("{user} let into {database}"),
            Err(e) => e,
        }
    }
}

fn run(s: &mut Session, sql: &str) {
    s.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code(s: &mut Session, sql: &str) -> String {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e.code.to_string(),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .pop()
    {
        Some(Output::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join("|"))
            .collect(),
        o => panic!("{sql}: {o:?}"),
    }
}

#[test]
fn each_database_is_its_own() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE shop; CREATE TABLE t (x int)");
    let mut shop = s.enter("root", "shop");
    assert_eq!(rows(&mut shop, "SELECT current_database()"), ["shop"]);
    assert_eq!(rows(&mut root, "SELECT current_database()"), ["nucleus"]);
    assert_eq!(code(&mut shop, "SELECT * FROM t"), "42P01");
    run(
        &mut shop,
        "CREATE TABLE t (y text); INSERT INTO t VALUES ('a')",
    );
    assert_eq!(rows(&mut root, "SELECT count(*) FROM t"), ["0"]);
    assert_eq!(
        rows(
            &mut shop,
            "SELECT name, owner, current FROM nc_catalog.databases ORDER BY 1"
        ),
        ["nucleus|NULL|f", "shop|root|t"]
    );
}

#[test]
fn closed_until_its_owner_opens_it() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE shop OWNER ann");
    // As if it were not there, for who may not enter.
    let (closed, none) = (s.refused("bob", "shop"), s.refused("bob", "shoq"));
    assert_eq!(closed.code, "3D000");
    assert_eq!(closed.message.replace("shop", "shoq"), none.message);
    assert_eq!(closed.hint, none.hint);
    let mut bob = s.enter("bob", "nucleus");
    let list = "SELECT name FROM nc_catalog.databases ORDER BY 1";
    assert_eq!(rows(&mut bob, list), ["nucleus"]);
    // Its owner grants from inside it; an administrator from anywhere.
    let mut ann = s.enter("ann", "shop");
    run(&mut ann, "GRANT CONNECT ON DATABASE shop TO bob");
    assert_eq!(rows(&mut bob, list), ["nucleus", "shop"]);
    s.enter("bob", "shop");
    run(&mut root, "REVOKE CONNECT ON DATABASE shop FROM bob");
    assert_eq!(s.refused("bob", "shop").code, "3D000");
    // The setting changes those made from then on.
    run(
        &mut root,
        "ALTER DATABASE nucleus SET new_database_access = open; CREATE DATABASE hall",
    );
    s.enter("bob", "hall");
    assert_eq!(s.refused("bob", "shop").code, "3D000");
}

#[test]
fn what_is_allowed_in_one_is_not_in_another() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE DATABASE a OWNER ann; CREATE DATABASE b OWNER bob; \
         GRANT CONNECT ON DATABASE b TO ann; GRANT CONNECT ON DATABASE a TO bob",
    );
    let (mut aa, mut ab) = (s.enter("ann", "a"), s.enter("ann", "b"));
    let (mut bb, mut ba) = (s.enter("bob", "b"), s.enter("bob", "a"));
    for owner in [&mut aa, &mut bb] {
        run(
            owner,
            "CREATE SCHEMA s; CREATE TABLE s.t (x int); INSERT INTO s.t VALUES (1)",
        );
    }
    run(
        &mut aa,
        "GRANT USAGE ON SCHEMA s TO bob; GRANT SELECT ON s.t TO bob",
    );
    assert_eq!(rows(&mut ba, "SELECT x FROM s.t"), ["1"]);
    // ann: everything in `a`, nothing in `b` but to be there.
    for sql in [
        "SELECT * FROM s.t",
        "INSERT INTO s.t VALUES (2)",
        "UPDATE s.t SET x = 2",
        "DELETE FROM s.t",
        "DROP TABLE s.t",
        "ALTER TABLE s.t ADD y int",
        "CREATE SCHEMA mine",
        "CREATE TABLE s.u (x int)",
        "GRANT SELECT ON s.t TO ann",
        "GRANT CONNECT ON DATABASE b TO ann",
        "ALTER DATABASE b OWNER TO ann",
        "ALTER DATABASE b RENAME TO c",
        "ALTER DATABASE b CONNECTION LIMIT 1",
        "ALTER DATABASE b SET statement_timeout = '1s'",
        "COMMENT ON DATABASE b IS 'mine'",
        "CREATE DATABASE c",
        "CREATE ROLE r",
    ] {
        assert_eq!(code(&mut ab, sql), "42501", "{sql}");
    }
    assert_eq!(code(&mut aa, "DROP DATABASE b"), "42501");
    // What was granted in `a` says nothing of `b`.
    assert_eq!(code(&mut ab, "SELECT * FROM s.t"), "42501");
}

#[test]
fn roles_are_the_servers() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE DATABASE shop; GRANT CONNECT ON DATABASE shop TO bob",
    );
    let mut shop = s.enter("root", "shop");
    run(
        &mut shop,
        "CREATE TABLE t (x int); CREATE ROLE team; GRANT SELECT ON t TO team",
    );
    assert_eq!(
        rows(
            &mut root,
            "SELECT count(*) FROM nc_catalog.roles WHERE name = 'team'"
        ),
        ["1"]
    );
    // A membership given on the main database is seen by a session of the
    // other at its next statement, one taken as well.
    let mut bob = s.enter("bob", "shop");
    assert_eq!(code(&mut bob, "SELECT * FROM t"), "42501");
    run(&mut root, "GRANT team TO bob");
    assert!(rows(&mut bob, "SELECT * FROM t").is_empty());
    run(&mut root, "REVOKE team FROM bob");
    assert_eq!(code(&mut bob, "SELECT * FROM t"), "42501");
    // No transaction spans two.
    run(&mut shop, "BEGIN");
    assert_eq!(code(&mut shop, "CREATE ROLE other"), "25001");
    run(&mut shop, "ROLLBACK");
    // One that owns or holds something in another database stays.
    assert_eq!(code(&mut root, "DROP ROLE team"), "2BP01");
    assert_eq!(code(&mut root, "ALTER ROLE team RENAME TO crew"), "2BP01");
    run(&mut shop, "REVOKE SELECT ON t FROM team");
    run(&mut root, "DROP ROLE team");
}

#[test]
fn made_changed_and_dropped() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "ALTER ROLE ann CREATEDB");
    let mut ann = s.enter("ann", "nucleus");
    run(
        &mut ann,
        "CREATE DATABASE shop WITH ENCODING 'UTF8' TEMPLATE template0",
    );
    assert_eq!(code(&mut ann, "CREATE DATABASE shop"), "42P04");
    run(&mut ann, "CREATE DATABASE IF NOT EXISTS shop");
    assert_eq!(code(&mut ann, "CREATE DATABASE x ENCODING latin1"), "0A000");
    for name in ["nucleus", "main", "\"a@b\"", "\"a/b\""] {
        assert_eq!(code(&mut ann, &format!("CREATE DATABASE {name}")), "42602");
    }
    run(&mut root, "CREATE BRANCH trial");
    assert_eq!(code(&mut ann, "CREATE DATABASE trial"), "42P04");
    assert_eq!(code(&mut root, "CREATE BRANCH shop"), "42P04");
    run(&mut ann, "GRANT CONNECT ON DATABASE shop TO bob");
    run(&mut ann, "ALTER DATABASE shop RENAME TO store");
    assert_eq!(s.refused("bob", "shop").code, "3D000");
    let bob = s.enter("bob", "store");
    run(&mut ann, "ALTER DATABASE store CONNECTION LIMIT 1");
    assert_eq!(s.refused("ann", "store").code, "53300");
    assert_eq!(code(&mut ann, "DROP DATABASE store"), "55006");
    // Refused, it is open as before.
    drop(bob);
    let mut inside = s.enter("ann", "store");
    assert_eq!(code(&mut inside, "DROP DATABASE store"), "55006");
    drop(inside);
    run(&mut ann, "DROP DATABASE store");
    assert_eq!(code(&mut ann, "DROP DATABASE store"), "3D000");
    run(&mut ann, "DROP DATABASE IF EXISTS store");
    assert!(s.host.stores.lock().unwrap().is_empty());
    // A new one of the name lets in nobody the old one did.
    run(&mut ann, "CREATE DATABASE store");
    assert_eq!(s.refused("bob", "store").code, "3D000");
}

#[test]
fn settings_are_a_databases_own() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE DATABASE shop; ALTER DATABASE shop SET batch_size = 7",
    );
    let value = "SELECT value FROM nc_catalog.database_settings WHERE name = 'batch_size'";
    let mut shop = s.enter("root", "shop");
    assert_eq!(rows(&mut shop, value), ["7"]);
    assert_eq!(rows(&mut root, value), ["1024"]);
    assert_eq!(
        code(&mut shop, "ALTER DATABASE shop SET password_min_length = 9"),
        "22023"
    );
    run(
        &mut shop,
        "ALTER DATABASE nucleus SET password_min_length = 9",
    );
    assert_eq!(code(&mut shop, "CREATE ROLE c PASSWORD 'short'"), "22023");
}

#[test]
fn what_was_cut_short_is_cleared_away() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    *s.host.fails.lock().unwrap() = true;
    assert_eq!(code(&mut root, "CREATE DATABASE shop"), "XX000");
    *s.host.fails.lock().unwrap() = false;
    run(&mut root, "CREATE DATABASE shop; CREATE DATABASE hall");
    let mut hall = s.enter("root", "hall");
    run(&mut hall, "CREATE TABLE kept (x int)");
    // The server stops while `shop` is being removed.
    let mut txn = s.home.begin(TxnOptions::default()).unwrap();
    let key = b"\x00\x35shop";
    let mut record = txn.get(key).unwrap().unwrap();
    let state = 1 + 8 + 4 + "shop".len() + 4 + "root".len();
    assert_eq!(record[state], 1);
    record[state] = 2;
    txn.put(key, &record).unwrap();
    txn.commit().unwrap();
    assert_eq!(s.refused("root", "shop").code, "3D000");
    assert!(s.start().is_empty());
    assert_eq!(s.host.stores.lock().unwrap().len(), 1);
    run(&mut root, "CREATE DATABASE shop");
    let mut hall = s.enter("root", "hall");
    assert!(rows(&mut hall, "SELECT * FROM kept").is_empty());
}

/// A secret is sealed by its database's own key: the record moved into
/// another does not open there.
#[test]
fn secrets_are_sealed_by_their_databases_key() {
    set_keyring(Some(Arc::new(StaticKey([0xAA; 32]))));
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE a; CREATE DATABASE b");
    let stores = ["a", "b"].map(|d| named(&s.home, d).unwrap().unwrap());
    let reveal = |kv: &Arc<dyn Kv>| {
        let txn = kv.begin(TxnOptions::read_only()).unwrap();
        nucleus_sql::secrets::reveal(&*txn, "api").map(|r| r.expose().to_string())
    };
    run(
        &mut s.enter("root", "a"),
        "CREATE SECRET api VALUE 'Badacsony'",
    );
    assert_eq!(reveal(&stores[0]).unwrap(), "Badacsony");
    let key = b"\x00\x14api";
    let record = stores[0]
        .begin(TxnOptions::read_only())
        .unwrap()
        .get(key)
        .unwrap()
        .unwrap();
    for other in [&stores[1], &s.home] {
        let mut txn = other.begin(TxnOptions::default()).unwrap();
        txn.put(key, &record).unwrap();
        txn.commit().unwrap();
        assert!(reveal(other).is_err());
    }
}
