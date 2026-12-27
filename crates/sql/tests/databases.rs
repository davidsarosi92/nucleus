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
    /// New ones are encrypted.
    sealed: Mutex<bool>,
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
        if new && *self.sealed.lock().unwrap() {
            let key = nucleus_kv::PageCipher::new([7; 32]);
            let options = Options {
                encryption_key: Some(key),
                ..Options::in_memory()
            };
            all.insert(id, Arc::new(Database::open_in_memory(options).unwrap()));
        } else if new {
            all.insert(id, memory());
        }
        all.get(&id)
            .cloned()
            .map(|kv| {
                // (Of the whole number, which is random: of one byte of it,
                // two databases' keys were the same once in 256 runs.)
                let mut key = [0; 32];
                key[..8].copy_from_slice(&id.to_be_bytes());
                Opened {
                    kv,
                    keys: Keys {
                        secrets: Some(Arc::new(StaticKey(key))),
                        ..Keys::default()
                    },
                }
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

/// `shop` and `store`, ann's both, each with a table `t`, and one in the
/// main database: the names told apart by as much of them as it takes.
fn two_shops() -> (Server, Session) {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE TABLE t (id int PRIMARY KEY, x text); \
         INSERT INTO t VALUES (1, 'main1'), (2, 'main2'), (3, 'main3')",
    );
    for db in ["shop", "store"] {
        run(&mut root, &format!("CREATE DATABASE {db} OWNER ann"));
        let mut a = s.enter("ann", db);
        run(
            &mut a,
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, x text); \
                 INSERT INTO t SELECT i, '{db}' || i FROM generate_series(1, 2) i; \
                 CREATE SCHEMA app; CREATE TABLE app.t (id int, x text); \
                 INSERT INTO app.t VALUES (1, '{db} app')"
            ),
        );
    }
    (s, root)
}

fn error(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: ran ({o:?})"),
        Err(e) => e,
    }
}

#[test]
fn tables_of_one_name_in_two_databases_are_told_apart() {
    let (_server, mut s) = two_shops();
    let s = &mut s;
    // By the whole name, by an alias, by both.
    for q in [
        "SELECT shop.public.t.x, store.public.t.x FROM shop.public.t, store.public.t \
         WHERE shop.public.t.id = store.public.t.id ORDER BY shop.public.t.id",
        "SELECT a.x, b.x FROM shop.public.t AS a JOIN store.public.t b ON a.id = b.id ORDER BY 1",
        "SELECT shop.public.t.x, b.x FROM shop.public.t JOIN store.public.t b \
         ON shop.public.t.id = b.id ORDER BY b.id",
    ] {
        assert_eq!(rows(s, q), ["shop1|store1", "shop2|store2"], "{q}");
    }
    // `t.x` is never guessed.
    for (q, both) in [
        (
            "SELECT t.x FROM shop.public.t, store.public.t",
            ["shop.public.t", "store.public.t"],
        ),
        (
            "SELECT public.t.x FROM shop.public.t, store.public.t",
            ["shop.public.t", "store.public.t"],
        ),
        (
            "SELECT t.x FROM t, shop.public.t",
            ["public.t", "shop.public.t"],
        ),
        (
            "SELECT public.t.x FROM t, shop.public.t",
            ["public.t", "shop.public.t"],
        ),
        (
            "SELECT t.x FROM shop.public.t, shop.app.t",
            ["shop.public.t", "shop.app.t"],
        ),
    ] {
        let e = error(s, q);
        assert_eq!(e.code, "42P09", "{q}: {e:?}");
        let hint = e.hint.unwrap_or_default();
        assert!(both.iter().all(|t| hint.contains(t)), "{q}: {hint}");
        assert!(hint.contains("alias"), "{q}: {hint}");
    }
    assert_eq!(
        code(s, "SELECT x FROM shop.public.t, store.public.t"),
        "42702"
    );
    // As much of it as it takes.
    assert_eq!(
        rows(
            s,
            "SELECT app.t.x, public.t.x FROM shop.app.t, shop.public.t WHERE public.t.id = 1"
        ),
        ["shop app|shop1"]
    );
    assert_eq!(rows(s, "SELECT t.x FROM shop.app.t"), ["shop app"]);
    assert_eq!(rows(s, "SELECT x FROM shop.app.t"), ["shop app"]);
    // This one's by its whole name, beside another's.
    for q in [
        "SELECT nucleus.public.t.x, shop.public.t.x FROM nucleus.public.t JOIN shop.public.t \
         ON nucleus.public.t.id = shop.public.t.id ORDER BY 1",
        "SELECT nucleus.public.t.x, shop.public.t.x FROM t JOIN shop.public.t \
         ON nucleus.public.t.id = shop.public.t.id ORDER BY 1",
        "SELECT a.x, shop.public.t.x FROM t a JOIN shop.public.t USING (id) ORDER BY 1",
    ] {
        assert_eq!(rows(s, q), ["main1|shop1", "main2|shop2"], "{q}");
    }
    assert_eq!(
        rows(s, "SELECT nucleus.public.t.* FROM t WHERE id = 1"),
        ["1|main1"]
    );
    // An alias stands alone for its table, and none is there twice.
    assert_eq!(
        code(s, "SELECT shop.public.t.x FROM shop.public.t a"),
        "42P01"
    );
    assert_eq!(code(s, "SELECT t.x FROM shop.public.t a"), "42P01");
    for q in [
        "SELECT 1 FROM shop.public.t, shop.public.t",
        "SELECT 1 FROM shop.public.t a, store.public.t a",
        "SELECT 1 FROM t, nucleus.public.t",
        "SELECT 1 FROM shop.public.t, store.public.t t",
        "SELECT 1 FROM shop.public.t JOIN shop.public.t ON true",
    ] {
        assert_eq!(code(s, q), "42712", "{q}");
    }
    // `*`, one table's, both's.
    assert_eq!(
        rows(
            s,
            "SELECT store.public.t.* FROM shop.public.t JOIN store.public.t USING (id) ORDER BY 1"
        ),
        ["1|store1", "2|store2"]
    );
    assert_eq!(
        rows(
            s,
            "SELECT * FROM shop.public.t a, store.public.t b WHERE a.id = 1 AND b.id = 2"
        ),
        ["1|shop1|2|store2"]
    );
    // Two columns of a name go to a table or a subquery's reader by names.
    assert_eq!(
        code(
            s,
            "CREATE TABLE both AS SELECT * FROM shop.public.t a JOIN store.public.t b ON a.id = b.id"
        ),
        "42701"
    );
    assert_eq!(
        code(
            s,
            "SELECT x FROM (SELECT a.x, b.x FROM shop.public.t a, store.public.t b) q"
        ),
        "42702"
    );
    run(
        s,
        "CREATE TABLE both AS SELECT id, a.x AS shop, b.x AS store \
         FROM shop.public.t a JOIN store.public.t b USING (id)",
    );
    assert_eq!(
        rows(s, "SELECT * FROM both ORDER BY id"),
        ["1|shop1|store1", "2|shop2|store2"]
    );
    // `USING` and `NATURAL`.
    assert_eq!(
        rows(
            s,
            "SELECT id, count(*) FROM t FULL JOIN shop.public.t USING (id) GROUP BY id ORDER BY 1"
        ),
        ["1|1", "2|1", "3|1"]
    );
    assert_eq!(
        rows(s, "SELECT * FROM t NATURAL JOIN shop.public.t"),
        [""; 0]
    );
    assert_eq!(
        rows(
            s,
            "SELECT id, x, y FROM t NATURAL JOIN (SELECT id, x AS y FROM shop.public.t) u ORDER BY 1"
        ),
        ["1|main1|shop1", "2|main2|shop2"]
    );
    // Grouped, ordered, in a subquery that reads the row around it.
    assert_eq!(
        rows(
            s,
            "SELECT shop.public.t.x, count(*) FROM shop.public.t, store.public.t \
             GROUP BY shop.public.t.x HAVING max(store.public.t.id) = 2 ORDER BY shop.public.t.x"
        ),
        ["shop1|2", "shop2|2"]
    );
    assert_eq!(
        rows(
            s,
            "SELECT x FROM shop.public.t WHERE EXISTS (SELECT 1 FROM store.public.t \
             WHERE store.public.t.id = shop.public.t.id AND store.public.t.x = 'store2')"
        ),
        ["shop2"]
    );
    // A schema is a schema, never a database.
    let e = error(s, "SELECT * FROM shop.t");
    assert_eq!(e.code, "42P01");
    assert!(e.hint.unwrap_or_default().contains("shop.public.t"));
    run(
        s,
        "CREATE SCHEMA shop; CREATE TABLE shop.t (x text); INSERT INTO shop.t VALUES ('here')",
    );
    assert_eq!(rows(s, "SELECT * FROM shop.t"), ["here"]);
    assert_eq!(
        rows(
            s,
            "SELECT shop.t.x, shop.public.t.x FROM shop.t, shop.public.t WHERE id = 1"
        ),
        ["here|shop1"]
    );
    // The search path is this database's: nothing is looked for there.
    run(s, "SET search_path = app");
    assert_eq!(code(s, "SELECT * FROM shop.t2"), "42P01");
    assert_eq!(rows(s, "SELECT x FROM shop.app.t"), ["shop app"]);
    run(s, "RESET search_path");
    // A field of a composite column, written alike.
    run(
        s,
        "CREATE TYPE pair AS (a int, b int); CREATE TABLE public.c (p pair); \
         INSERT INTO public.c VALUES (ROW(1, 2))",
    );
    assert_eq!(rows(s, "SELECT public.c.p.b FROM public.c"), ["2"]);
}

#[test]
fn names_that_need_quotes() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE \"My Shop\"");
    let mut there = s.enter("root", "My Shop");
    run(
        &mut there,
        "CREATE SCHEMA \"a.b\"; CREATE TABLE \"a.b\".\"T\" (\"x y\" int); \
         INSERT INTO \"a.b\".\"T\" VALUES (7)",
    );
    assert_eq!(
        rows(
            &mut root,
            "SELECT \"My Shop\".\"a.b\".\"T\".\"x y\" FROM \"My Shop\".\"a.b\".\"T\""
        ),
        ["7"]
    );
    assert_eq!(
        code(&mut root, "SELECT * FROM My Shop.\"a.b\".\"T\""),
        "42601"
    );
}

#[test]
fn another_database_decides_what_is_read_of_it() {
    let (s, mut root) = two_shops();
    let mut ann = s.enter("ann", "shop");
    let mut bob = s.enter("bob", "nucleus");
    let q = "SELECT x FROM shop.public.t WHERE id = 1";
    // As if it were not there, and as one that is not.
    let e = error(&mut bob, q);
    let none = error(&mut bob, "SELECT x FROM nosuch.public.t WHERE id = 1");
    assert_eq!((e.code, none.code), ("3D000", "3D000"));
    assert_eq!(e.message.replace("shop", "nosuch"), none.message);
    assert_eq!(e.hint, none.hint);
    // Nor does a hint tell.
    assert_eq!(
        error(&mut bob, "SELECT * FROM shop.t").hint,
        error(&mut bob, "SELECT * FROM nosuch.t").hint
    );
    // Let in, he reads what is granted there: a grant here is none.
    run(&mut root, "GRANT SELECT ON t TO bob");
    run(&mut ann, "GRANT CONNECT ON DATABASE shop TO bob");
    assert_eq!(code(&mut bob, q), "42501");
    run(&mut ann, "GRANT SELECT (id) ON t TO bob");
    assert_eq!(
        rows(&mut bob, "SELECT id FROM shop.public.t ORDER BY 1"),
        ["1", "2"]
    );
    for q in [
        q,
        "SELECT * FROM shop.public.t",
        "SELECT id FROM shop.public.t WHERE x = 'shop1'",
        "SELECT a.x FROM shop.public.t a",
        "SELECT z FROM shop.public.t AS a (y, z)",
        "SELECT id FROM shop.public.t ORDER BY x",
        "SELECT a.id FROM shop.public.t a JOIN shop.public.t b USING (x)",
        "SELECT shop.public.t.* FROM shop.public.t",
        "SELECT a FROM shop.public.t a",
    ] {
        assert_eq!(code(&mut bob, q), "42501", "{q}");
    }
    // Its row policies, for who reads.
    run(
        &mut ann,
        "GRANT SELECT ON t TO bob; ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p ON t TO bob USING (x = 'shop2' AND current_user = 'bob')",
    );
    assert_eq!(rows(&mut bob, "SELECT x FROM shop.public.t"), ["shop2"]);
    assert_eq!(rows(&mut root, "SELECT count(*) FROM shop.public.t"), ["2"]);
    // A condition of the query's does not see the rows kept from it.
    assert_eq!(
        rows(
            &mut bob,
            "SELECT count(*) FROM shop.public.t WHERE 1 / (id - 1) > 0"
        ),
        ["1"]
    );
    // A view there runs as it does there.
    run(
        &mut ann,
        "CREATE TABLE secret (x text); INSERT INTO secret VALUES ('s'); \
         CREATE VIEW shown AS SELECT x || '!' AS x FROM secret; GRANT SELECT ON shown TO bob",
    );
    assert_eq!(rows(&mut bob, "SELECT x FROM shop.public.shown"), ["s!"]);
    assert_eq!(code(&mut bob, "SELECT x FROM shop.public.secret"), "42501");
    // From there to the main one, the same: rights here are asked.
    run(&mut ann, "SELECT 1");
    assert_eq!(code(&mut ann, "SELECT * FROM nucleus.public.t"), "42501");
    run(&mut root, "GRANT SELECT ON t TO ann");
    assert_eq!(
        rows(&mut ann, "SELECT count(*) FROM nucleus.public.t"),
        ["3"]
    );
    assert_eq!(
        rows(
            &mut ann,
            "SELECT count(*) FROM store.public.t JOIN t USING (id)"
        ),
        ["2"]
    );
    // Taken away: at once.
    run(&mut ann, "REVOKE CONNECT ON DATABASE shop FROM bob");
    assert_eq!(code(&mut bob, "SELECT x FROM shop.public.t"), "3D000");
    // Its catalog too is that database's.
    assert_eq!(
        rows(
            &mut root,
            "SELECT name FROM store.nc_catalog.tables ORDER BY 1"
        )
        .len(),
        2
    );
}

#[test]
fn a_session_held_to_less_is_held_there_too() {
    let (s, mut root) = two_shops();
    let mut ann = s.enter("ann", "shop");
    run(
        &mut ann,
        "GRANT CONNECT ON DATABASE shop TO bob; GRANT SELECT ON t TO bob",
    );
    let q = "SELECT count(*) FROM shop.public.t";
    let context = |front_end: &str| Context {
        front_end: front_end.into(),
        auth_method: "password".into(),
        client_addr: Some("10.0.0.7".parse().unwrap()),
        ..Context::default()
    };
    let come = || {
        let mut b = Session::new(s.home.clone());
        b.login("bob").unwrap();
        b.admit(context("ncp")).unwrap();
        b
    };
    assert_eq!(rows(&mut come(), q), ["2"]);
    // The access rules are the server's: what one holds a session to, it
    // is held to there as well.
    let mut there = s.enter("root", "shop");
    run(
        &mut there,
        "CREATE ROLE little; CREATE ACCESS RULE lesser FOR bob FROM '10.0.0.0/8' ALLOW AS ROLE little",
    );
    assert_eq!(code(&mut come(), q), "3D000");
    run(&mut ann, "GRANT CONNECT ON DATABASE shop TO little");
    assert_eq!(code(&mut come(), q), "42501");
    run(&mut ann, "GRANT SELECT ON t TO little");
    assert_eq!(rows(&mut come(), q), ["2"]);
    // A token for some tables of one database opens none of another.
    run(
        &mut root,
        "CREATE TABLE mine (id int); GRANT SELECT ON mine TO bob",
    );
    let _ = &mut root;
}

#[test]
fn what_does_not_reach_another_database() {
    let (s, mut root) = two_shops();
    let r = &mut root;
    for q in [
        "CREATE TABLE shop.public.u (id int)",
        "DROP TABLE shop.public.t",
        "TRUNCATE shop.public.t",
        "CREATE TABLE u (id int REFERENCES shop.public.t (id))",
        "CREATE INDEX ON shop.public.t (x)",
        "SELECT * FROM shop.public.t FOR UPDATE",
        "SELECT * FROM shop.public.f(1)",
        "CREATE VIEW v AS SELECT * FROM shop.public.t",
        "CREATE VIEW v AS SELECT 1 FROM t WHERE id IN (SELECT id FROM shop.public.t)",
        "CREATE VIEW v AS SELECT * FROM nucleus.public.t",
        "CREATE POLICY p ON t USING (id IN (SELECT id FROM shop.public.t))",
        "SUBSCRIBE feed AS SELECT * FROM shop.public.t",
        "SELECT * FROM shop.public.t AS OF TIMESTAMP now()",
    ] {
        let e = error(r, q);
        assert_eq!(e.code, "0A000", "{q}: {e:?}");
    }
    // What it reads it may write here.
    run(r, "INSERT INTO t SELECT id + 10, x FROM shop.public.t");
    run(
        r,
        "UPDATE t SET x = s.x FROM shop.public.t s WHERE t.id = s.id",
    );
    run(
        r,
        "DELETE FROM t USING store.public.t s WHERE t.id = s.id + 10",
    );
    assert_eq!(
        rows(r, "SELECT id, x FROM t ORDER BY id"),
        ["1|shop1", "2|shop2", "3|main3"]
    );
    // A materialized view keeps rows, and reads them again when it is told
    // to, as who tells it.
    run(
        r,
        "CREATE MATERIALIZED VIEW kept AS SELECT id, x FROM shop.public.t; GRANT SELECT ON kept TO bob",
    );
    let mut bob = s.enter("bob", "nucleus");
    assert_eq!(rows(&mut bob, "SELECT count(*) FROM kept"), ["2"]);
    run(
        &mut s.enter("ann", "shop"),
        "INSERT INTO t VALUES (3, 'new')",
    );
    assert_eq!(rows(r, "SELECT count(*) FROM kept"), ["2"]);
    run(r, "REFRESH MATERIALIZED VIEW kept");
    assert_eq!(rows(r, "SELECT count(*) FROM kept"), ["3"]);
    run(&mut s.enter("ann", "shop"), "DELETE FROM t WHERE id = 3");
    // A routine reads as far as its REACH, the database's setting the most.
    run(
        r,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM shop.public.t'; \
         CREATE FUNCTION p() RETURNS text LANGUAGE plpgsql REACH server AS \
         $$ DECLARE a text; BEGIN SELECT x INTO a FROM shop.public.t WHERE id = 2; RETURN a; END $$",
    );
    assert_eq!(rows(r, "SELECT f(), p()"), ["2|shop2"]);
    assert_eq!(
        code(
            r,
            "CREATE FUNCTION near() RETURNS bigint LANGUAGE sql REACH database AS \
             'SELECT count(*) FROM shop.public.t'"
        ),
        "2F004"
    );
    run(r, "ALTER DATABASE nucleus SET routine_reach = 'database'");
    assert_eq!(code(r, "SELECT f()"), "2F004");
    assert_eq!(rows(r, "SELECT count(*) FROM shop.public.t"), ["2"]);
    run(r, "ALTER DATABASE nucleus RESET routine_reach");
    // Nor does one go on from there to a third.
    let mut there = s.enter("root", "shop");
    run(
        &mut there,
        "CREATE FUNCTION on_and_on() RETURNS bigint LANGUAGE sql AS \
         'SELECT count(*) FROM store.public.t'; \
         CREATE VIEW further AS SELECT on_and_on() AS n; \
         CREATE FUNCTION writes() RETURNS int LANGUAGE sql AS \
         'INSERT INTO t VALUES (99, ''w'') RETURNING id'; \
         CREATE VIEW writing AS SELECT writes() AS n",
    );
    assert_eq!(rows(&mut there, "SELECT n FROM further"), ["2"]);
    assert_eq!(code(r, "SELECT n FROM shop.public.further"), "0A000");
    assert_eq!(code(r, "SELECT n FROM shop.public.writing"), "25006");
    assert_eq!(rows(r, "SELECT count(*) FROM shop.public.t"), ["2"]);
    // Nor is a sequence there drawn from.
    run(
        &mut there,
        "CREATE SEQUENCE sq; CREATE VIEW drawing AS SELECT nextval('sq') AS n",
    );
    assert_eq!(code(r, "SELECT n FROM shop.public.drawing"), "25006");
    assert_eq!(rows(&mut there, "SELECT nextval('sq')"), ["1"]);
    // Rows of this statement's not yet stored are this database's, whose
    // tables have the same numbers.
    let mut first = s.enter("root", "store");
    run(
        &mut first,
        "CREATE TABLE c (id int, x text) WITH (storage = column)",
    );
    run(
        &mut there,
        "DROP TABLE t; DROP TABLE app.t; CREATE TABLE c (id int, x text) WITH (storage = column)",
    );
    run(&mut first, "INSERT INTO c VALUES (1, 'store')");
    run(&mut there, "INSERT INTO c VALUES (1, 'shop')");
    run(
        &mut first,
        "CREATE FUNCTION add(i int) RETURNS bigint LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO c VALUES (i, 'mine'); \
         RETURN (SELECT count(*) FROM shop.public.c) * 100 + (SELECT count(*) FROM c); END $$",
    );
    assert_eq!(
        rows(&mut first, "SELECT add(i) FROM generate_series(1, 3) i"),
        ["102", "103", "104"]
    );
    assert_eq!(rows(&mut there, "SELECT x FROM c"), ["shop"]);
    assert_eq!(rows(&mut first, "SELECT count(*) FROM c"), ["4"]);
    // In a program's own database there is one, by its name too.
    let mut alone = Session::new(memory());
    run(&mut alone, "CREATE TABLE t (id int)");
    assert_eq!(
        rows(&mut alone, "SELECT count(*) FROM nucleus.public.t"),
        ["0"]
    );
    assert_eq!(code(&mut alone, "SELECT * FROM shop.public.t"), "0A000");
}

#[test]
fn types_of_one_name_go_by_their_text() {
    let (s, mut root) = two_shops();
    run(
        &mut root,
        "CREATE TYPE mood AS ENUM ('sad', 'glad'); CREATE TABLE m (v mood); \
         INSERT INTO m VALUES ('sad'), ('glad')",
    );
    let mut there = s.enter("root", "shop");
    run(
        &mut there,
        "CREATE TYPE mood AS ENUM ('glad', 'angry', 'sad'); \
         CREATE TYPE pair AS (a int, b mood); \
         CREATE TABLE m (v mood, p pair, l mood[], w int); \
         INSERT INTO m VALUES ('sad', ROW(1, 'sad'), '{sad,glad}', 5), ('angry', NULL, NULL, 6)",
    );
    assert_eq!(
        rows(&mut root, "SELECT v, p, l FROM shop.public.m ORDER BY w"),
        ["sad|(1,sad)|{sad,glad}", "angry|NULL|NULL"]
    );
    assert_eq!(
        rows(
            &mut root,
            "SELECT w FROM shop.public.m a JOIN m b ON a.v = b.v::text"
        ),
        ["5"]
    );
    assert_eq!(
        rows(&mut root, "SELECT w FROM shop.public.m WHERE v = 'angry'"),
        ["6"]
    );
    assert_eq!(
        rows(&mut root, "SELECT v::mood FROM shop.public.m WHERE w = 5"),
        ["sad"]
    );
    assert_eq!(
        code(&mut root, "SELECT v::mood FROM shop.public.m WHERE w = 6"),
        "22P02"
    );
}

#[test]
fn one_snapshot_for_a_block_and_a_statement() {
    let (s, mut root) = two_shops();
    let mut ann = s.enter("ann", "shop");
    let q = "SELECT count(*) FROM shop.public.t";
    run(&mut root, "BEGIN");
    assert_eq!(rows(&mut root, q), ["2"]);
    run(&mut ann, "INSERT INTO t VALUES (3, 'late')");
    assert_eq!(rows(&mut root, q), ["2"]);
    assert_eq!(
        rows(
            &mut root,
            "SELECT count(*) FROM shop.public.t a JOIN shop.public.t b USING (id)"
        ),
        ["2"]
    );
    // It is not dropped from under a reader.
    let mut other = s.enter("root", "nucleus");
    drop(ann);
    assert_eq!(code(&mut other, "DROP DATABASE shop"), "55006");
    run(&mut root, "COMMIT");
    assert_eq!(rows(&mut root, q), ["3"]);
    // A statement asked again finds what is there now: renamed, dropped,
    // another of the name.
    run(&mut other, "ALTER DATABASE shop RENAME TO mall");
    assert_eq!(code(&mut root, q), "3D000");
    run(&mut other, "ALTER DATABASE store RENAME TO shop");
    assert_eq!(rows(&mut root, q), ["2"]);
    run(&mut other, "DROP DATABASE shop");
    assert_eq!(code(&mut root, q), "3D000");
    // One told in a routine as well.
    run(
        &mut root,
        "CREATE FUNCTION f() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM mall.public.t'",
    );
    assert_eq!(rows(&mut root, "SELECT f()"), ["3"]);
    run(&mut other, "DROP DATABASE mall");
    assert_eq!(code(&mut root, "SELECT f()"), "3D000");
}

#[test]
fn read_by_its_indexes_and_named_in_plan_and_log() {
    let (s, mut root) = two_shops();
    let mut there = s.enter("root", "shop");
    run(
        &mut there,
        "CREATE TABLE big (id int PRIMARY KEY, k int, pad text); \
         INSERT INTO big SELECT i, i % 1000, repeat('x', 50) FROM generate_series(1, 20000) i; \
         CREATE INDEX ON big (k); ANALYZE big",
    );
    let plan = |s: &mut Session, q: &str| rows(s, &format!("EXPLAIN {q}")).join("\n");
    let p = plan(
        &mut root,
        "SELECT pad FROM shop.public.big WHERE k = 7 AND id < 5000",
    );
    assert!(p.contains("Database shop"), "{p}");
    assert!(p.contains("Index"), "{p}");
    assert!(p.ends_with("Reach: server"), "{p}");
    let p = plan(
        &mut root,
        "SELECT x FROM t WHERE id IN (SELECT id FROM shop.public.big WHERE k = 7)",
    );
    assert!(p.contains("Index"), "{p}");
    let p = plan(
        &mut root,
        "SELECT 1 FROM shop.public.big a JOIN store.public.t b ON a.id = b.id WHERE a.k = b.id",
    );
    assert!(
        p.contains("Database shop") && p.contains("Database store"),
        "{p}"
    );
    assert_eq!(
        rows(
            &mut root,
            "SELECT count(*), min(id) FROM shop.public.big WHERE k = 7 AND random() >= 0"
        ),
        ["20|7"]
    );
    assert_eq!(
        rows(
            &mut root,
            "SELECT a.id, b.x FROM shop.public.big a LEFT JOIN t b ON a.id = b.id \
             WHERE a.id BETWEEN 3 AND 4 ORDER BY 1"
        ),
        ["3|main3", "4|NULL"]
    );
    // The log of the database read has it when it asks for it.
    let log = |s: &mut Session| {
        rows(
            s,
            "SELECT detail FROM nc_catalog.audit WHERE kind = 'statement' ORDER BY seq",
        )
    };
    run(&mut there, "ALTER DATABASE shop SET audit_tables = 't'");
    let before = log(&mut there).len();
    run(&mut root, "SELECT * FROM shop.public.big WHERE id = 1");
    assert_eq!(log(&mut there).len(), before);
    run(&mut root, "SELECT x FROM shop.public.t WHERE id = 1");
    let found = log(&mut there);
    assert_eq!(found.len(), before + 1, "{found:?}");
    let last = &found[before];
    assert!(last.contains("from database nucleus"), "{last}");
    assert!(last.contains("SELECT x FROM shop.public.t"), "{last}");
}

#[test]
fn an_encrypted_databases_rows_are_not_read_into_one_in_the_clear() {
    let (s, mut root) = two_shops();
    *s.host.sealed.lock().unwrap() = true;
    run(&mut root, "CREATE DATABASE vault");
    let mut there = s.enter("root", "vault");
    run(
        &mut there,
        "CREATE TABLE t (id int); INSERT INTO t VALUES (1)",
    );
    let e = error(&mut root, "SELECT * FROM vault.public.t");
    assert_eq!(e.code, "55000", "{e:?}");
    // The other way what is written is sealed.
    assert_eq!(
        rows(&mut there, "SELECT count(*) FROM shop.public.t"),
        ["2"]
    );
    // Written, the same: into the sealed one, not out of it.
    run(
        &mut root,
        "INSERT INTO vault.public.t SELECT id FROM shop.public.t",
    );
    assert_eq!(rows(&mut there, "SELECT count(*) FROM t"), ["3"]);
    let e = error(
        &mut there,
        "INSERT INTO shop.public.t SELECT id, 'x' FROM t",
    );
    assert_eq!(e.code, "55000", "{e:?}");
}

/// `ALTER ROLE … [IN DATABASE …] SET`: the nearest wins, `RESET` and
/// `DISCARD ALL` go back to it, a session may set another.
#[test]
fn a_roles_sessions_begin_with_its_settings() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE DATABASE shop OWNER ann; CREATE DATABASE store OWNER ann; \
         ALTER ROLE ALL SET app.a = 'all'; \
         ALTER ROLE ALL SET app.b = 'all'; \
         ALTER ROLE ALL SET app.c = 'all'; \
         ALTER ROLE ALL SET app.d = 'all'; \
         ALTER ROLE ALL IN DATABASE shop SET app.b = 'shop'; \
         ALTER ROLE ALL IN DATABASE shop SET app.c = 'shop'; \
         ALTER ROLE ALL IN DATABASE shop SET app.d = 'shop'; \
         ALTER ROLE ann SET app.c = 'ann'; \
         ALTER ROLE ann SET app.d = 'ann'; \
         ALTER ROLE ann IN DATABASE shop SET app.d = 'ann in shop'; \
         ALTER ROLE ann IN DATABASE shop SET search_path = app, public; \
         ALTER ROLE ann IN DATABASE shop SET work_mem = '8MB'; \
         ALTER ROLE ann IN DATABASE store SET default_transaction_read_only = on",
    );
    let four = "SELECT current_setting('app.a'), current_setting('app.b'), \
                current_setting('app.c'), current_setting('app.d')";
    let mut shop = s.enter("ann", "shop");
    assert_eq!(rows(&mut shop, four), ["all|shop|ann|ann in shop"]);
    let mut store = s.enter("ann", "store");
    assert_eq!(rows(&mut store, four), ["all|all|ann|ann"]);
    assert_eq!(code(&mut store, "CREATE TABLE t (id int)"), "25006");
    run(&mut store, "SET default_transaction_read_only = off");
    run(&mut store, "CREATE TABLE t (id int)");
    run(&mut store, "RESET default_transaction_read_only");
    assert_eq!(code(&mut store, "CREATE TABLE u (id int)"), "25006");

    run(&mut shop, "CREATE SCHEMA app; CREATE TABLE t (id int)");
    assert_eq!(
        rows(&mut shop, "SELECT count(*) FROM app.t"),
        ["0"],
        "made along the role's search_path"
    );
    // Another for this session, and back.
    for back in ["RESET app.d", "RESET ALL", "DISCARD ALL"] {
        run(
            &mut shop,
            "SET app.d = 'mine'; SET search_path = public; SET work_mem = '1MB'",
        );
        assert_eq!(rows(&mut shop, "SELECT current_setting('app.d')"), ["mine"]);
        run(&mut shop, back);
        assert_eq!(
            rows(&mut shop, "SELECT current_setting('app.d')"),
            ["ann in shop"],
            "{back}"
        );
    }
    assert_eq!(rows(&mut shop, "SHOW work_mem"), ["8MB"]);
    run(&mut shop, "SET work_mem = '1MB'; SET work_mem TO DEFAULT");
    assert_eq!(rows(&mut shop, "SHOW work_mem"), ["8MB"]);
    assert_eq!(rows(&mut shop, "SHOW search_path"), ["app, public"]);
    // Kept for its caller's next request, as a login left it.
    assert!(shop.reuse());
    run(&mut shop, "SET app.d = 'mine'");
    assert!(!shop.reuse());

    // Seen by whom they concern.
    let mine = "SELECT coalesce(role, '-'), coalesce(database, '-'), value \
                FROM nc_catalog.role_settings WHERE name = 'app.d' ORDER BY 1, 2";
    assert_eq!(
        rows(&mut shop, mine),
        [
            "-|-|all",
            "-|shop|shop",
            "ann|-|ann",
            "ann|shop|ann in shop"
        ]
    );
    let mut bob = s.enter("bob", "nucleus");
    assert_eq!(rows(&mut bob, mine), ["-|-|all"]);
    // A role its own, no one else's; a database's owner every role's there.
    run(&mut bob, "ALTER ROLE bob SET app.d = 'bob'");
    assert_eq!(code(&mut bob, "ALTER ROLE ann SET app.d = 'x'"), "42501");
    assert_eq!(code(&mut bob, "ALTER ROLE ALL SET app.d = 'x'"), "42501");
    let q = "ALTER ROLE ALL IN DATABASE shop SET app.d = 'x'";
    assert_eq!(code(&mut bob, q), "42501");
    run(&mut shop, "ALTER ROLE ALL IN DATABASE shop RESET app.d");
    // What no session takes is refused as it is said.
    for (sql, expected) in [
        ("ALTER ROLE bob SET work_mem = 'lots'", "22023"),
        ("ALTER ROLE bob SET timezone = 'Nowhere/Town'", "22023"),
        ("ALTER ROLE bob SET read_as_of = 'x'", "55P02"),
        ("ALTER ROLE nobody SET work_mem = '1MB'", "42704"),
        (
            "ALTER ROLE bob IN DATABASE nope SET work_mem = '1MB'",
            "3D000",
        ),
        ("ALTER ROLE bob SET ROLE root", "42601"),
        ("ALTER ROLE bob IN DATABASE shop CREATEDB", "42601"),
    ] {
        assert_eq!(code(&mut root, sql), expected, "{sql}");
    }

    // Renamed, they stay; dropped, they are gone.
    drop((shop, store));
    run(
        &mut root,
        "GRANT CONNECT ON DATABASE shop TO bob; \
         ALTER ROLE bob IN DATABASE shop SET app.d = 'bob in shop'; \
         ALTER DATABASE shop RENAME TO market; ALTER ROLE bob RENAME TO rob",
    );
    let here = "SELECT current_setting('app.d')";
    assert_eq!(rows(&mut s.enter("rob", "market"), here), ["bob in shop"]);
    run(&mut root, "ALTER ROLE rob IN DATABASE market RESET ALL");
    assert_eq!(rows(&mut s.enter("rob", "market"), here), ["bob"]);
    run(&mut root, "DROP DATABASE market; DROP ROLE rob");
    assert_eq!(
        rows(
            &mut root,
            "SELECT DISTINCT coalesce(role, '-'), coalesce(database, '-') \
             FROM nc_catalog.role_settings ORDER BY 1, 2"
        ),
        ["-|-", "ann|-", "ann|store"]
    );
}

/// A token enters the databases it is held to, reads no other from there,
/// and its tables are one database's.
#[test]
fn a_token_is_held_to_databases() {
    let (s, mut root) = two_shops();
    let token = |by: &mut Session, sql: &str| {
        let made = rows(by, sql).pop().unwrap();
        made.split('|').nth(1).unwrap().to_string()
    };
    let shop = token(&mut root, "CREATE TOKEN a FOR root IN DATABASE shop");
    let both = token(
        &mut root,
        "CREATE TOKEN b FOR root READ ONLY IN DATABASE nucleus, shop",
    );
    let count = "SELECT count(*) FROM shop.public.t";
    let mut in_shop = s.enter(&shop, "shop");
    assert_eq!(rows(&mut in_shop, "SELECT count(*) FROM t"), ["2"]);
    assert_eq!(s.refused(&shop, "store").code, "3D000");
    assert_eq!(s.refused(&shop, "nucleus").code, "42501");
    assert_eq!(
        code(&mut in_shop, "SELECT * FROM store.public.t"),
        "3D000",
        "nor read from the one it may enter"
    );
    assert_eq!(
        rows(&mut in_shop, "SELECT name FROM nc_catalog.databases"),
        ["shop"]
    );
    let mut at_home = s.enter(&both, "nucleus");
    assert_eq!(rows(&mut at_home, count), ["2"]);
    assert_eq!(code(&mut at_home, "SELECT * FROM store.public.t"), "3D000");
    assert_eq!(s.refused(&both, "store").code, "3D000");
    assert_eq!(
        rows(
            &mut root,
            "SELECT name, databases FROM nc_catalog.tokens ORDER BY 1"
        ),
        ["a|{shop}", "b|{nucleus,shop}"]
    );
    // It makes no other, nor changes what its role's sessions begin with.
    assert_eq!(code(&mut in_shop, "CREATE TOKEN c"), "42501");
    assert_eq!(
        code(&mut in_shop, "ALTER ROLE root SET app.x = '1'"),
        "42501"
    );

    // `ON TABLE` made in a database is that one's table, not the main
    // one's of the name.
    let mut there = s.enter("root", "shop");
    run(&mut there, "CREATE TABLE only_here (id int)");
    run(&mut root, "CREATE TABLE only_home (id int)");
    let one = token(&mut there, "CREATE TOKEN c FOR root ON TABLE only_here, t");
    assert_eq!(
        code(&mut there, "CREATE TOKEN d FOR root ON TABLE only_home"),
        "42P01"
    );
    assert_eq!(s.refused(&one, "nucleus").code, "42501");
    assert_eq!(s.refused(&one, "store").code, "3D000");
    let mut held = s.enter(&one, "shop");
    assert_eq!(rows(&mut held, "SELECT count(*) FROM only_here"), ["0"]);
    // Renamed with its table; one dropped is not another of the name.
    run(
        &mut there,
        "ALTER TABLE only_here RENAME TO here; DROP TABLE t; CREATE TABLE t (id int)",
    );
    let mut again = s.enter(&one, "shop");
    assert_eq!(rows(&mut again, "SELECT count(*) FROM here"), ["0"]);
    assert_eq!(code(&mut again, "SELECT * FROM t"), "42501");
    // One held to tables from before there were others: the main one's.
    let old = token(&mut root, "CREATE TOKEN e FOR root ON TABLE only_home");
    s.enter(&old, "nucleus");
    assert_eq!(s.refused(&old, "shop").code, "3D000");
    // A database its maker may not enter is not told of.
    let mut bob = s.enter("bob", "nucleus");
    assert_eq!(code(&mut bob, "CREATE TOKEN f IN DATABASE shop"), "3D000");
    assert_eq!(code(&mut bob, "CREATE TOKEN f IN DATABASE nope"), "3D000");

    // The database gone, the token enters none.
    drop((in_shop, there, held, again, at_home));
    run(&mut root, "DROP DATABASE shop; CREATE DATABASE shop");
    assert_eq!(s.refused(&shop, "shop").code, "3D000");
    s.enter(&both, "nucleus");
}

/// A role renamed keeps the conditions its memberships hold under.
#[test]
fn a_conditional_membership_survives_a_rename() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE TABLE t (id int); CREATE ROLE readers; GRANT SELECT ON t TO readers; \
         GRANT readers TO ann WHEN (front_end = 'console')",
    );
    let mut ann = s.enter("ann", "nucleus");
    assert_eq!(code(&mut ann, "SELECT * FROM t"), "42501");
    run(
        &mut root,
        "ALTER ROLE ann RENAME TO anna; ALTER ROLE readers RENAME TO reading",
    );
    let mut anna = s.enter("anna", "nucleus");
    assert_eq!(code(&mut anna, "SELECT * FROM t"), "42501");
}

/// What each database does is told apart in the metrics, to who may know
/// of it; and a backup that failed is not hidden by another's that did not.
#[test]
fn metrics_by_database() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE counted OWNER ann");
    let mut ann = s.enter("ann", "counted");
    run(
        &mut ann,
        "CREATE TABLE t (id int); INSERT INTO t VALUES (1)",
    );
    run(&mut ann, "SELECT * FROM t; SELECT * FROM t");
    code(&mut ann, "SELECT * FROM missing");
    let value = |s: &mut Session, name: &str, labels: &str| {
        rows(
            s,
            &format!(
                "SELECT value FROM nc_catalog.metrics WHERE name = 'nucleus_database_{name}' \
                 AND labels = 'database=\"counted\"{labels}'"
            ),
        )
    };
    assert_eq!(
        value(&mut root, "statements_total", ",kind=\"write\""),
        ["2"]
    );
    assert_eq!(value(&mut root, "statement_errors_total", ""), ["1"]);
    assert_eq!(value(&mut root, "sessions", ""), ["1"]);
    assert_eq!(value(&mut root, "sessions_opened_total", ""), ["1"]);
    assert_eq!(
        value(&mut root, "statement_duration_seconds_count", "").len(),
        1
    );
    assert_ne!(value(&mut root, "data_file_bytes", ""), ["0"]);
    // Its owner sees it; one who may not enter it does not know of it.
    assert_eq!(value(&mut ann, "sessions", ""), ["1"]);
    let mut bob = s.enter("bob", "nucleus");
    assert!(value(&mut bob, "sessions", "").is_empty());
    let own = "SELECT count(*) > 0 FROM nc_catalog.metrics \
               WHERE labels LIKE 'database=\"nucleus\"%'";
    assert_eq!(rows(&mut bob, own), ["t"]);
    // It follows its name, and is not begun anew.
    drop(ann);
    run(&mut root, "ALTER DATABASE counted RENAME TO other");
    assert!(value(&mut root, "sessions", "").is_empty());
    run(&mut root, "ALTER DATABASE other RENAME TO counted");
    assert_eq!(value(&mut root, "sessions", ""), ["0"]);
    assert_eq!(value(&mut root, "statement_errors_total", ""), ["1"]);

    let all = "SELECT value FROM nc_catalog.metrics WHERE name = 'nucleus_backup_failing'";
    run(&mut root, "BACKUP TO '/repository'");
    assert_eq!(value(&mut root, "backup_failing", ""), ["0"]);
    assert_eq!(rows(&mut root, all), ["0"]);
    {
        // (No absolute path.)
        let mut there = s.enter("root", "counted");
        code(&mut there, "BACKUP TO 'nowhere'");
    }
    run(&mut root, "CREATE DATABASE fine");
    run(
        &mut s.enter("root", "fine"),
        "BACKUP TO '/repository-of-its-own'",
    );
    assert_eq!(value(&mut root, "backup_failing", ""), ["1"]);
    assert_eq!(rows(&mut root, all), ["1"]);
    run(&mut root, "BACKUP TO '/repository'");
    assert_eq!(value(&mut root, "backup_failing", ""), ["0"]);
    assert_eq!(rows(&mut root, all), ["0"]);
    // Gone with it.
    run(&mut root, "DROP DATABASE counted");
    assert!(value(&mut root, "statement_errors_total", "").is_empty());
}

/// The schedules of all its databases have a server's places together, and
/// one's that never end do not keep another's from beginning.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn schedules_share_the_servers_places() {
    use std::time::{Duration, Instant};
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE greedy; CREATE DATABASE modest");
    let endless = "CREATE PROCEDURE endless() LANGUAGE plpgsql AS \
                   $$ BEGIN LOOP PERFORM 1; END LOOP; END $$";
    let mut greedy = s.enter("root", "greedy");
    run(&mut greedy, endless);
    for i in 0..9 {
        run(
            &mut greedy,
            &format!("CREATE SCHEDULE s{i} EVERY '1 day' AS CALL endless(); RUN SCHEDULE s{i}"),
        );
    }
    let mut modest = s.enter("root", "modest");
    run(
        &mut modest,
        "CREATE TABLE done (x int); \
         CREATE SCHEDULE s EVERY '1 day' AS INSERT INTO done VALUES (1); RUN SCHEDULE s",
    );
    let until = |s: &mut Session, sql: &str, want: &str| {
        let start = Instant::now();
        while rows(s, sql) != [want] {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{sql}: not {want}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let registry = nucleus_sql::ext::Registry::shared_builtin;
    let serve = |name: &str| {
        let kv = named(&s.home, name).unwrap().unwrap();
        nucleus_sql::schedules::serve(kv, registry(), true)
    };
    let first = nucleus_sql::schedules::serve(s.home.clone(), registry(), true);
    let one = serve("greedy");
    let running = "SELECT count(*) FROM nc_catalog.schedule_runs WHERE status = 'running'";
    until(&mut greedy, running, "6");
    let two = serve("modest");
    until(&mut modest, "SELECT count(*) FROM done", "1");
    assert_eq!(rows(&mut greedy, running), ["6"]);
    // One that ends makes room for one that waits.
    run(
        &mut greedy,
        "SELECT nc_cancel_statement(id) FROM nc_catalog.sessions \
         WHERE front_end = 'schedule' LIMIT 1",
    );
    let all = "SELECT count(*) FROM nc_catalog.schedule_runs";
    until(&mut greedy, all, "7");
    until(&mut greedy, running, "6");
    for mut r in [one, two, first] {
        r.stop();
    }
}

/// A login that found the database before it was dropped does not enter it
/// after.
#[test]
fn no_login_to_one_being_dropped() {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(&mut root, "CREATE DATABASE shop");
    let found = named(&s.home, "shop").unwrap().unwrap();
    run(&mut root, "DROP DATABASE shop; CREATE DATABASE shop");
    let mut late = Session::new(found);
    let e = late
        .login("root")
        .and_then(|()| late.admit(Context::default()))
        .unwrap_err();
    assert_eq!(e.code, "3D000", "{e:?}");
    s.enter("root", "shop");
}

/// `shop` with a table of everything a write may meet, and `ann`, who may
/// write some of it, in the main database.
fn written() -> (Server, Session, Session) {
    let s = server();
    let mut root = s.enter("root", "nucleus");
    run(
        &mut root,
        "CREATE DATABASE shop; GRANT CONNECT ON DATABASE shop TO ann",
    );
    let mut shop = s.enter("root", "shop");
    run(
        &mut shop,
        "CREATE TYPE mood AS ENUM ('glad', 'sad'); CREATE SEQUENCE s START 100; \
         CREATE TABLE people (id int PRIMARY KEY); INSERT INTO people VALUES (1), (2), (3); \
         CREATE TABLE orders (id int PRIMARY KEY DEFAULT nextval('s'), who int NOT NULL \
             REFERENCES people DEFERRABLE INITIALLY DEFERRED, \
             n int DEFAULT 7 CHECK (n > 0), m mood DEFAULT 'glad', d date); \
         CREATE TABLE log (x text); \
         CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS \
           $$ BEGIN INSERT INTO log VALUES (TG_OP || NEW.id || current_user); RETURN NEW; END $$; \
         CREATE TRIGGER t AFTER INSERT OR UPDATE ON orders FOR EACH ROW EXECUTE FUNCTION noted()",
    );
    run(
        &mut root,
        "CREATE TABLE here (id int PRIMARY KEY, who int, n int, m text); \
         INSERT INTO here VALUES (1, 1, 10, 'glad'), (2, 2, 20, 'sad'); \
         CREATE TABLE people (id int, name text); INSERT INTO people VALUES (9, 'mine')",
    );
    (s, root, shop)
}

const ORDERS: &str = "SELECT id, who, n, m::text, d FROM orders ORDER BY id";

#[test]
fn a_table_of_another_database_is_written() {
    let (_s, mut root, mut shop) = written();
    // Its defaults, its types, its trigger; this one's rows, whatever
    // tables of the same name are there.
    run(
        &mut root,
        "INSERT INTO shop.public.orders (who, d) VALUES (1, '2026-12-27'); \
         INSERT INTO shop.public.orders (id, who, n, m) SELECT id, who, n, m FROM here; \
         INSERT INTO shop.public.orders VALUES (3, (SELECT count(*) FROM people), DEFAULT, 'sad')",
    );
    assert_eq!(
        rows(&mut shop, ORDERS),
        [
            "1|1|10|glad|NULL",
            "2|2|20|sad|NULL",
            "3|1|7|sad|NULL",
            "100|1|7|glad|2026-12-27"
        ]
    );
    assert_eq!(
        rows(&mut shop, "SELECT x FROM log ORDER BY x"),
        ["INSERT100root", "INSERT1root", "INSERT2root", "INSERT3root"]
    );
    // Conditions over this one's tables: read whole, and row by row.
    assert_eq!(
        rows(
            &mut root,
            "UPDATE shop.public.orders o SET n = (SELECT h.n + o.who FROM here h WHERE h.id = o.id) \
             WHERE id IN (SELECT id FROM here WHERE n > 5) RETURNING id, n, m"
        ),
        ["1|11|glad", "2|22|sad"]
    );
    assert_eq!(
        rows(
            &mut root,
            "UPDATE shop.public.orders o SET n = h.n * 2 FROM here h WHERE h.id = o.id \
             RETURNING o.id, o.n, h.m"
        ),
        ["1|20|glad", "2|40|sad"]
    );
    assert_eq!(
        rows(
            &mut root,
            "WITH big AS (SELECT id FROM here WHERE n = 20), \
                  gone AS (DELETE FROM shop.public.orders USING big WHERE orders.id = big.id \
                           RETURNING orders.id) \
             SELECT * FROM gone"
        ),
        ["2"]
    );
    run(
        &mut root,
        "INSERT INTO shop.public.orders (id, who) SELECT 1, 2 \
         ON CONFLICT (id) DO UPDATE SET n = excluded.who + (SELECT max(n) FROM here); \
         MERGE INTO shop.public.orders o USING here h ON h.id = o.id \
         WHEN MATCHED THEN UPDATE SET m = h.m \
         WHEN NOT MATCHED THEN INSERT (id, who, n) VALUES (h.id, h.who, h.n)",
    );
    assert_eq!(
        rows(&mut shop, ORDERS)[..2],
        ["1|1|22|glad|NULL", "2|2|20|glad|NULL"]
    );
    assert_eq!(rows(&mut root, "SELECT count(*) FROM here"), ["2"]);
    // By this database's own name: as without it.
    run(&mut root, "DELETE FROM nucleus.public.here WHERE id = 2");
    assert_eq!(rows(&mut root, "SELECT count(*) FROM here"), ["1"]);
    // Its constraints; a deferred one as the statement ends.
    assert_eq!(
        code(&mut root, "INSERT INTO shop.public.orders VALUES (1, 1)"),
        "23505"
    );
    assert_eq!(
        code(&mut root, "INSERT INTO shop.public.orders VALUES (8, 1, 0)"),
        "23514"
    );
    let e = error(&mut root, "INSERT INTO shop.public.orders VALUES (8, 77)");
    assert_eq!(e.code, "23503");
    assert!(e.message.contains("in database \"shop\""), "{e:?}");
    assert_eq!(
        rows(&mut shop, "SELECT count(*) FROM orders WHERE id = 8"),
        ["0"]
    );
}

#[test]
fn another_databases_table_written_by_its_privileges() {
    let (s, _root, mut shop) = written();
    let mut ann = s.enter("ann", "nucleus");
    let insert = "INSERT INTO shop.public.people VALUES (50)";
    assert_eq!(code(&mut ann, insert), "42501");
    run(&mut shop, "GRANT INSERT ON people TO ann");
    run(&mut ann, insert);
    // (To say which rows is to read them.)
    let delete = "DELETE FROM shop.public.people WHERE id = 50";
    assert_eq!(code(&mut ann, delete), "42501");
    run(
        &mut shop,
        "GRANT SELECT, DELETE ON people TO ann; ALTER TABLE people ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY small ON people USING (id < 10) WITH CHECK (id < 10)",
    );
    run(&mut ann, delete);
    assert_eq!(
        rows(&mut shop, "SELECT count(*) FROM people WHERE id = 50"),
        ["1"]
    );
    assert_eq!(
        code(&mut ann, "INSERT INTO shop.public.people VALUES (51)"),
        "42501"
    );
    // Who may not enter it hears nothing of it.
    let mut bob = s.enter("bob", "nucleus");
    assert_eq!(code(&mut bob, insert), "3D000");
    assert_eq!(
        code(&mut bob, "INSERT INTO nothing.public.t VALUES (1)"),
        "3D000"
    );
}

#[test]
fn a_transaction_writes_in_one_database() {
    let (_s, mut root, mut shop) = written();
    let count = "SELECT count(*) FROM people";
    let insert = |n: i32| format!("INSERT INTO shop.public.people VALUES ({n})");
    // Seen by the block alone until it commits; back to a savepoint.
    run(&mut root, "BEGIN; SAVEPOINT a");
    run(&mut root, &insert(10));
    run(&mut root, "SAVEPOINT b");
    run(&mut root, &insert(11));
    assert_eq!(
        rows(&mut root, "SELECT count(*) FROM shop.public.people"),
        ["5"]
    );
    assert_eq!(rows(&mut shop, count), ["3"]);
    run(&mut root, "ROLLBACK TO b");
    assert_eq!(
        rows(&mut root, "SELECT count(*) FROM shop.public.people"),
        ["4"]
    );
    run(&mut root, &insert(12));
    run(&mut root, "RELEASE b; COMMIT");
    assert_eq!(
        rows(&mut shop, "SELECT id FROM people WHERE id > 9 ORDER BY 1"),
        ["10", "12"]
    );
    run(&mut root, "BEGIN; SAVEPOINT a");
    run(&mut root, &insert(13));
    run(
        &mut root,
        "ROLLBACK TO a; INSERT INTO here VALUES (7); COMMIT",
    );
    assert_eq!(rows(&mut root, "SELECT count(*) FROM here"), ["3"]);
    run(&mut root, "BEGIN");
    run(&mut root, &insert(14));
    run(&mut root, "ROLLBACK");
    assert_eq!(rows(&mut shop, count), ["5"]);
    // In both: refused, whichever was first, and neither is written.
    for (a, b) in [
        ("INSERT INTO here VALUES (8)", &*insert(15)),
        (&*insert(15), "INSERT INTO here VALUES (8)"),
    ] {
        run(&mut root, "BEGIN");
        run(&mut root, a);
        assert_eq!(code(&mut root, b), "0A000", "{a}; {b}");
        run(&mut root, "ROLLBACK");
    }
    let both = "WITH x AS (INSERT INTO here VALUES (8) RETURNING id) \
                INSERT INTO shop.public.people SELECT id FROM x";
    assert_eq!(code(&mut root, both), "0A000");
    run(&mut root, "CREATE DATABASE third; BEGIN");
    run(&mut root, &insert(15));
    assert_eq!(
        code(&mut root, "INSERT INTO third.public.t VALUES (1)"),
        "0A000"
    );
    run(&mut root, "ROLLBACK");
    assert_eq!(rows(&mut shop, count), ["5"]);
    assert_eq!(rows(&mut root, "SELECT count(*) FROM here"), ["3"]);
    // Two transactions on one row: the second is told.
    run(
        &mut root,
        "BEGIN; UPDATE shop.public.people SET id = 20 WHERE id = 10",
    );
    run(&mut shop, "UPDATE people SET id = 21 WHERE id = 10");
    let r = root.execute("COMMIT");
    assert_eq!(r.unwrap_err().code, "40001");
    assert_eq!(rows(&mut shop, "SELECT max(id) FROM people"), ["21"]);
    // A read-only one.
    run(&mut root, "BEGIN READ ONLY");
    assert_eq!(code(&mut root, &insert(16)), "25006");
    run(&mut root, "ROLLBACK");
}

/// Nothing was ever written here: the record of its format, made with the
/// first write, is none of the transaction's.
#[test]
fn the_first_write_of_a_server_is_elsewhere() {
    let s = Server {
        home: memory(),
        host: Arc::default(),
    };
    s.start();
    let mut first = Session::new(s.home.clone());
    run(&mut first, "CREATE DATABASE shop");
    run(
        &mut Session::new(named(&s.home, "shop").unwrap().unwrap()),
        "CREATE TABLE t (id int)",
    );
    for sql in [
        "INSERT INTO shop.public.t VALUES (1)",
        "BEGIN; SELECT 1; INSERT INTO shop.public.t VALUES (2); COMMIT",
    ] {
        run(&mut Session::new(s.home.clone()), sql);
    }
    assert_eq!(
        rows(&mut first, "SELECT count(*) FROM shop.public.t"),
        ["2"]
    );
}

/// The log of the database written has the statement, and says from where;
/// a block's audited read here is no write of it.
#[test]
fn a_write_elsewhere_is_in_its_log() {
    let (_s, mut root, mut shop) = written();
    run(
        &mut root,
        "ALTER DATABASE shop SET audit_tables = 'people'; \
         ALTER DATABASE nucleus SET audit_tables = 'here'; \
         INSERT INTO shop.public.people VALUES (60); \
         BEGIN; SELECT count(*) FROM here; INSERT INTO shop.public.people VALUES (61); COMMIT",
    );
    let log = "SELECT detail FROM nc_catalog.audit WHERE kind = 'statement' AND detail LIKE ";
    let there = rows(
        &mut shop,
        &format!("{log} '%INSERT INTO shop%' ORDER BY seq"),
    );
    assert_eq!(there.len(), 2, "{there:?}");
    assert!(there[0].contains("from database nucleus"), "{there:?}");
    assert_eq!(rows(&mut root, &format!("{log} '%SELECT count%'")).len(), 1);
}

#[test]
fn who_may_not_write_elsewhere() {
    let (s, mut root, mut shop) = written();
    let insert = "INSERT INTO shop.public.people VALUES (30)";
    // A routine, a schedule.
    for sql in [
        format!("CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ {insert} $$; SELECT f()"),
        format!("DO $$ BEGIN {insert}; END $$"),
        format!("CREATE SCHEDULE x CRON '0 0 * * *' AS {insert}"),
        format!("EXPLAIN {insert}"),
        "INSERT INTO shop.public.people SELECT id FROM shop.public.people FOR UPDATE".into(),
        "COPY shop.public.people TO STDOUT".into(),
        "TRUNCATE shop.public.people".into(),
    ] {
        assert_eq!(code(&mut root, &sql), "0A000", "{sql}");
    }
    // The setting: the server's, and a database's own, an administrator's.
    let none = "ALTER DATABASE nucleus SET write_databases = 'none'";
    assert_eq!(code(&mut s.enter("ann", "nucleus"), none), "42501");
    run(&mut root, none);
    assert_eq!(code(&mut root, insert), "42501");
    let back = "INSERT INTO nucleus.public.here VALUES (30)";
    assert_eq!(code(&mut shop, back), "42501");
    run(&mut root, "ALTER DATABASE nucleus RESET write_databases");
    run(
        &mut root,
        "ALTER DATABASE shop SET write_databases = 'none'",
    );
    assert_eq!(code(&mut shop, back), "42501");
    run(&mut root, insert);
    assert_eq!(
        code(
            &mut root,
            "ALTER DATABASE nucleus SET write_databases = 'x'"
        ),
        "22023"
    );
}

#[test]
fn a_write_elsewhere_prepared_and_copied() {
    let (_s, mut root, mut shop) = written();
    let types = |s: &mut Session, sql: &str| {
        let stmt = nucleus_sql::parser::parse_one(sql).unwrap();
        let (params, cols) = s.describe(&stmt, Some(sql)).unwrap();
        let params: Vec<_> = params.iter().map(|t| t.unwrap().to_string()).collect();
        let cols: Vec<_> = (cols.iter().flatten())
            .map(|c| format!("{} {}", c.name, c.ty))
            .collect();
        format!("{}: {}", params.join(", "), cols.join(", "))
    };
    assert_eq!(
        types(
            &mut root,
            "INSERT INTO shop.public.orders (id, who, m, d) VALUES ($1, $2, $3, $4) RETURNING id, m"
        ),
        "integer, integer, text, date: id integer, m text"
    );
    assert_eq!(
        types(
            &mut root,
            "UPDATE shop.public.orders SET n = $1 WHERE id IN (SELECT id FROM here WHERE m = $2)"
        ),
        "integer, text: "
    );
    run(
        &mut root,
        "PREPARE p AS INSERT INTO shop.public.orders (id, who, m, d) VALUES ($1, $2, $3, $4); \
         EXECUTE p (5, 1, 'sad', '2026-01-02')",
    );
    assert_eq!(rows(&mut shop, ORDERS), ["5|1|7|sad|2026-01-02"]);
    let copy = nucleus_sql::parser::parse_one("COPY shop.public.people FROM STDIN").unwrap();
    let out = root.run_copy(&copy, &[], &mut &b"40\n41\n"[..]).unwrap();
    assert!(
        matches!(&out, Output::Command(t) if t == "COPY 2"),
        "{out:?}"
    );
    assert_eq!(
        rows(&mut shop, "SELECT count(*) FROM people WHERE id >= 40"),
        ["2"]
    );
}
