// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The PostgreSQL front end: the SQL layer's scripts and this module's run
//! over the wire (PLAN.md §M12 "done when"), authentication, and the
//! extended protocol through a real PostgreSQL driver.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_pg_compat::Pg;
use nucleus_platform::sim::SimPlatform;
use nucleus_server::{Config, serve_front_end};
use nucleus_testkit::slt::{Cell, Connection, SqlError, run_script};

/// This module's scripts (in its folder): (name, text).
pub fn own_scripts() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|f| f.extension().is_some_and(|e| e == "slt"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|f| {
            (
                f.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(f).unwrap(),
            )
        })
        .collect()
}

fn start(config: Config) -> SocketAddr {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || serve_front_end(Arc::new(Pg), listener, db, config));
    addr
}

/// A minimal client for the simple query protocol.
struct Client {
    s: TcpStream,
}

fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![tag];
    m.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    m.extend_from_slice(body);
    m
}

fn error_fields(body: &[u8]) -> SqlError {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let f = body[i];
        let end = i + 1 + body[i + 1..].iter().position(|&c| c == 0).unwrap();
        let v = String::from_utf8_lossy(&body[i + 1..end]).into_owned();
        match f {
            b'C' => code = v,
            b'M' => msg = v,
            _ => {}
        }
        i = end + 1;
    }
    SqlError { code, message: msg }
}

impl Client {
    fn connect(addr: SocketAddr, password: Option<&str>) -> Result<Self, SqlError> {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut body = 196_608i32.to_be_bytes().to_vec();
        for kv in ["user", "test", "database", "nucleus"] {
            body.extend_from_slice(kv.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut startup = ((body.len() + 4) as i32).to_be_bytes().to_vec();
        startup.extend(body);
        s.write_all(&startup).unwrap();
        let mut c = Self { s };
        let mut scram = nucleus_server::ScramClient::new(password.unwrap_or(""), "test-nonce");
        loop {
            let (tag, body) = c.read();
            match tag {
                // SCRAM-SHA-256: AuthenticationSASL, SASLContinue, SASLFinal.
                b'R' if body[3] == 10 => {
                    assert_eq!(&body[4..], b"SCRAM-SHA-256\0\0");
                    let first = scram.first();
                    let mut p = b"SCRAM-SHA-256\0".to_vec();
                    p.extend_from_slice(&(first.len() as i32).to_be_bytes());
                    p.extend_from_slice(first.as_bytes());
                    c.s.write_all(&message(b'p', &p)).unwrap();
                }
                b'R' if body[3] == 11 => {
                    let last = scram
                        .respond(std::str::from_utf8(&body[4..]).unwrap())
                        .unwrap();
                    c.s.write_all(&message(b'p', last.as_bytes())).unwrap();
                }
                b'R' if body[3] == 12 => {
                    scram
                        .verify(std::str::from_utf8(&body[4..]).unwrap())
                        .unwrap();
                }
                // Never cleartext (3), nor any other method.
                b'R' if body[3] != 0 => panic!("authentication request {}", body[3]),
                b'E' => return Err(error_fields(&body)),
                b'Z' => return Ok(c),
                _ => {}
            }
        }
    }

    fn read(&mut self) -> (u8, Vec<u8>) {
        let mut h = [0u8; 5];
        self.s.read_exact(&mut h).unwrap();
        let len = i32::from_be_bytes(h[1..5].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        self.s.read_exact(&mut body).unwrap();
        (h[0], body)
    }
}

impl Connection for Client {
    fn run(&mut self, sql: &str) -> Result<Option<Vec<Vec<Cell>>>, SqlError> {
        let mut q = sql.as_bytes().to_vec();
        q.push(0);
        self.s.write_all(&message(b'Q', &q)).unwrap();
        let mut rows: Option<Vec<Vec<Cell>>> = None;
        let mut err = None;
        loop {
            let (tag, body) = self.read();
            match tag {
                b'T' => rows = Some(Vec::new()),
                b'D' => {
                    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut at = 2;
                    let mut row = Vec::with_capacity(n);
                    for _ in 0..n {
                        let len = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
                        at += 4;
                        if len < 0 {
                            row.push(None);
                        } else {
                            row.push(Some(
                                String::from_utf8(body[at..at + len as usize].to_vec()).unwrap(),
                            ));
                            at += len as usize;
                        }
                    }
                    rows.get_or_insert_with(Vec::new).push(row);
                }
                // COPY … TO STDOUT: its lines as rows of one column, as
                // the core's front ends give them.
                b'H' => rows = Some(Vec::new()),
                b'd' => {
                    let line = String::from_utf8(body.to_vec()).unwrap();
                    let line = line.strip_suffix('\n').unwrap_or(&line).to_string();
                    rows.get_or_insert_with(Vec::new).push(vec![Some(line)]);
                }
                b'E' => err = Some(error_fields(&body)),
                b'Z' => return err.map_or(Ok(rows), Err),
                _ => {}
            }
        }
    }
}

/// The SQL layer's scripts and pg-compat's (the PostgreSQL front end's
/// sessions have it).
#[test]
fn sql_scripts_over_the_wire() {
    let mut scripts: Vec<(String, String)> = nucleus_testkit::core_scripts()
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect();
    scripts.extend(
        own_scripts()
            .into_iter()
            .map(|(n, s)| (format!("pg-compat/{n}"), s)),
    );
    let mut failures = Vec::new();
    let mut ran = 0;
    for (name, script) in scripts.iter().filter(|(n, _)| nucleus_testkit::picked(n)) {
        let addr = start(Config::trust());
        let mut connect =
            || -> Box<dyn Connection> { Box::new(Client::connect(addr, None).unwrap()) };
        failures.extend(run_script(script, name, &mut connect));
        ran += 1;
    }
    assert!(ran >= 9, "only {ran} scripts");
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn password_authentication() {
    let addr = start(Config::password("test", "s3cret"));
    let err = Client::connect(addr, Some("wrong"))
        .err()
        .expect("wrong password accepted");
    assert_eq!(err.code, "28P01");
    let mut c = Client::connect(addr, Some("s3cret")).unwrap();
    assert_eq!(
        c.run("SELECT 1").unwrap(),
        Some(vec![vec![Some("1".into())]])
    );
}

#[test]
fn ssl_is_declined_and_plain_connections_continue() {
    let addr = start(Config::trust());
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = 8i32.to_be_bytes().to_vec();
    req.extend_from_slice(&80_877_103i32.to_be_bytes());
    s.write_all(&req).unwrap();
    let mut answer = [0u8; 1];
    s.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"N");
}

#[test]
fn a_real_driver_with_the_extended_protocol() {
    use postgres::{Client as Pg, NoTls, error::SqlState};

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();

    pg.batch_execute(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, score DOUBLE PRECISION, ok BOOLEAN)",
    )
    .unwrap();
    // A hint arrives as PostgreSQL's (the H field).
    let e = pg.batch_execute("SELECT nmae FROM t").unwrap_err();
    let db = e.as_db_error().unwrap();
    assert_eq!(db.code(), &SqlState::UNDEFINED_COLUMN);
    assert_eq!(db.hint(), Some("Perhaps you meant column \"name\"."));
    let insert = pg.prepare("INSERT INTO t VALUES ($1, $2, $3, $4)").unwrap();
    for (id, name, score, ok) in [
        (1i64, Some("anna"), 1.5f64, true),
        (2, None, -2.25, false),
        (3, Some("cili"), 0.0, true),
    ] {
        assert_eq!(pg.execute(&insert, &[&id, &name, &score, &ok]).unwrap(), 1);
    }

    // Typed parameters in WHERE, typed (binary) results.
    let rows = pg
        .query(
            "SELECT id, name, score, ok FROM t WHERE score > $1 ORDER BY id",
            &[&-1.0f64],
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, i64>(0), 1);
    assert_eq!(rows[0].get::<_, Option<String>>(1).as_deref(), Some("anna"));
    assert_eq!(rows[0].get::<_, f64>(2), 1.5);
    assert!(rows[0].get::<_, bool>(3));
    let row = pg
        .query_one("SELECT name FROM t WHERE id = $1", &[&2i64])
        .unwrap();
    assert_eq!(row.get::<_, Option<String>>(0), None);
    let n: i64 = pg
        .query_one("SELECT count(*) FROM t WHERE name LIKE $1", &[&"%i%"])
        .unwrap()
        .get(0);
    assert_eq!(n, 1);

    // SQLSTATE codes reach the driver.
    let err = pg
        .execute(&insert, &[&1i64, &"dup", &0.0f64, &true])
        .unwrap_err();
    assert_eq!(err.code(), Some(&SqlState::UNIQUE_VIOLATION));
    let err = pg.query("SELECT * FROM missing", &[]).unwrap_err();
    assert_eq!(err.code(), Some(&SqlState::UNDEFINED_TABLE));

    // Transactions: rollback and commit.
    let mut tx = pg.transaction().unwrap();
    tx.execute("DELETE FROM t WHERE id = $1", &[&1i64]).unwrap();
    tx.rollback().unwrap();
    let mut tx = pg.transaction().unwrap();
    tx.execute("UPDATE t SET score = score * 2 WHERE id = $1", &[&3i64])
        .unwrap();
    // A portal fetched two rows at a time.
    let stmt = tx.prepare("SELECT id FROM t ORDER BY id").unwrap();
    let portal = tx.bind(&stmt, &[]).unwrap();
    let first = tx.query_portal(&portal, 2).unwrap();
    let rest = tx.query_portal(&portal, 2).unwrap();
    assert_eq!((first.len(), rest.len()), (2, 1));
    tx.commit().unwrap();
    assert_eq!(pg.query("SELECT id FROM t", &[]).unwrap().len(), 3);

    // RETURNING through the extended protocol.
    let r = pg
        .query_one(
            "INSERT INTO t (id, name) VALUES ($1, $2) RETURNING id, name",
            &[&9i64, &"new"],
        )
        .unwrap();
    assert_eq!(
        (r.get::<_, i64>(0), r.get::<_, String>(1)),
        (9, "new".to_string())
    );

    // The simple query protocol too.
    let msgs = pg.simple_query("SELECT 1 AS one; SELECT 'x'").unwrap();
    assert!(msgs.len() >= 4);
}

/// A prepared statement is checked at each bind against the catalog as it
/// is: run again while its result is the same, refused (`0A000`, as
/// PostgreSQL refuses it) once another session's DDL changed it, and fine
/// prepared again.
#[test]
fn a_prepared_statement_whose_result_changed_is_refused() {
    use postgres::{Client as Pg, NoTls, error::SqlState};

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let (mut a, mut b) = (
        Pg::connect(&url, NoTls).unwrap(),
        Pg::connect(&url, NoTls).unwrap(),
    );
    a.batch_execute(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'x')",
    )
    .unwrap();
    let all = a.prepare("SELECT * FROM t WHERE id = $1").unwrap();
    let one = a.prepare("SELECT v FROM t WHERE id = $1").unwrap();
    for _ in 0..3 {
        assert_eq!(a.query(&all, &[&1i64]).unwrap()[0].len(), 2);
    }
    // Another session's DDL that keeps `one`'s result as it was.
    b.batch_execute("ALTER TABLE t ADD COLUMN w INT").unwrap();
    let err = a.query(&all, &[&1i64]).unwrap_err();
    assert_eq!(err.code(), Some(&SqlState::FEATURE_NOT_SUPPORTED));
    let row = a.query_one(&one, &[&1i64]).unwrap();
    assert_eq!(row.get::<_, String>(0), "x");
    let all = a.prepare("SELECT * FROM t WHERE id = $1").unwrap();
    assert_eq!(a.query(&all, &[&1i64]).unwrap()[0].len(), 3);
}

/// json as PostgreSQL drivers see it: type `jsonb` (oid 3802), a version
/// byte and the text in binary format, the text in text format; a `json`
/// parameter (oid 114, the text alone) read as json too.
/// Notices and an error's fields, as PostgreSQL's drivers read them, by the
/// simple protocol and the extended one (PLAN.md §M30 A8 F4).
#[test]
fn notices_and_an_errors_fields() {
    use std::sync::{Arc, Mutex};
    let addr = start(Config::default());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let mut config = postgres::Config::new();
    config
        .host("127.0.0.1")
        .port(addr.port())
        .user("nucleus")
        .password("nucleus");
    let into = Arc::clone(&heard);
    config.notice_callback(move |n| {
        into.lock().unwrap().push(format!(
            "{} {} {}",
            n.severity(),
            n.message(),
            n.detail().unwrap_or("-")
        ));
    });
    let mut c = config.connect(postgres::NoTls).unwrap();
    c.batch_execute(
        "CREATE TABLE t (id integer PRIMARY KEY); INSERT INTO t VALUES (1);
         CREATE FUNCTION f(n integer) RETURNS integer LANGUAGE plpgsql AS
         $$ BEGIN RAISE NOTICE 'n is %', n USING DETAIL = 'more'; RETURN n; END $$",
    )
    .unwrap();
    c.batch_execute("SELECT f(1)").unwrap();
    let row = c.query_one("SELECT f($1)", &[&2i32]).unwrap();
    assert_eq!(row.get::<_, i32>(0), 2);
    let e = c.batch_execute("INSERT INTO t VALUES (1)").unwrap_err();
    let e = e.as_db_error().unwrap();
    assert_eq!((e.schema(), e.table()), (Some("public"), Some("t")));
    assert_eq!(e.constraint(), Some("t_pkey"));
    let e = c
        .execute("DO $$ BEGIN PERFORM 1 / 0; END $$", &[])
        .unwrap_err();
    let place = e.as_db_error().unwrap().where_().unwrap().to_string();
    assert!(place.ends_with("line 1 at PERFORM"), "{place}");
    assert_eq!(
        *heard.lock().unwrap(),
        ["NOTICE n is 1 more", "NOTICE n is 2 more"]
    );
}

#[test]
fn json_through_a_real_driver() {
    use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
    use postgres::{Client as Pg, NoTls};

    #[derive(Debug, PartialEq)]
    struct Jsonb(String);

    impl<'a> FromSql<'a> for Jsonb {
        fn from_sql(
            _: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            let (v, text) = raw.split_first().ok_or("empty")?;
            assert_eq!(*v, 1);
            Ok(Jsonb(String::from_utf8(text.to_vec())?))
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::JSONB
        }
    }

    impl ToSql for Jsonb {
        fn to_sql(
            &self,
            ty: &Type,
            out: &mut postgres::types::private::BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            if *ty == Type::JSONB {
                out.extend_from_slice(&[1]);
            }
            out.extend_from_slice(self.0.as_bytes());
            Ok(IsNull::No)
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::JSONB || *ty == Type::JSON
        }
        to_sql_checked!();
    }

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute("CREATE TABLE j (id INT PRIMARY KEY, doc JSONB)")
        .unwrap();
    pg.execute(
        "INSERT INTO j VALUES (1, $1)",
        &[&Jsonb("{\"b\": [1, 2.50], \"a\": null}".into())],
    )
    .unwrap();
    let json = pg
        .prepare_typed("INSERT INTO j VALUES (2, $1)", &[Type::JSON])
        .unwrap();
    pg.execute(&json, &[&Jsonb("[true]".into())]).unwrap();
    let rows = pg.query("SELECT doc FROM j ORDER BY id", &[]).unwrap();
    assert_eq!(rows[0].columns()[0].type_(), &Type::JSONB);
    assert_eq!(
        rows[0].get::<_, Jsonb>(0),
        Jsonb("{\"a\": null, \"b\": [1, 2.5]}".into())
    );
    assert_eq!(rows[1].get::<_, Jsonb>(0), Jsonb("[true]".into()));
    let text = pg.simple_query("SELECT doc FROM j WHERE id = 1").unwrap();
    let postgres::SimpleQueryMessage::Row(r) = &text[1] else {
        panic!("{text:?}")
    };
    assert_eq!(r.get(0), Some("{\"a\": null, \"b\": [1, 2.5]}"));
    // `jsonb[]` (oid 3807), in binary both ways; `json[]` (199) taken.
    pg.batch_execute("CREATE TABLE ja (id INT PRIMARY KEY, docs JSONB[])")
        .unwrap();
    let docs = || {
        vec![
            Some(Jsonb("{\"a\": 1}".into())),
            None,
            Some(Jsonb("2".into())),
        ]
    };
    pg.execute("INSERT INTO ja VALUES (1, $1)", &[&docs()])
        .unwrap();
    let json = pg
        .prepare_typed("INSERT INTO ja VALUES (2, $1)", &[Type::JSON_ARRAY])
        .unwrap();
    pg.execute(&json, &[&docs()]).unwrap();
    let rows = pg
        .query("SELECT docs FROM ja WHERE docs = $1", &[&docs()])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].columns()[0].type_(), &Type::JSONB_ARRAY);
    assert_eq!(rows[1].get::<_, Vec<Option<Jsonb>>>(0), docs());
}

/// A uuid as PostgreSQL drivers see it: type `uuid` (oid 2950), its 16
/// bytes in binary format, its canonical text in text format.
#[test]
fn uuid_through_a_real_driver() {
    use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
    use postgres::{Client as Pg, NoTls};

    #[derive(Debug, PartialEq)]
    struct Uuid([u8; 16]);

    impl<'a> FromSql<'a> for Uuid {
        fn from_sql(
            _: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(Uuid(raw.try_into()?))
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::UUID
        }
    }

    impl ToSql for Uuid {
        fn to_sql(
            &self,
            _: &Type,
            out: &mut postgres::types::private::BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            out.extend_from_slice(&self.0);
            Ok(IsNull::No)
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::UUID
        }
        to_sql_checked!();
    }

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute("CREATE TABLE u (id UUID PRIMARY KEY, n INT)")
        .unwrap();
    let id = Uuid([
        0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd, 0x38, 0x0a,
        0x11,
    ]);
    pg.execute("INSERT INTO u VALUES ($1, 1)", &[&id]).unwrap();
    let row = pg
        .query_one("SELECT id, n FROM u WHERE id = $1", &[&id])
        .unwrap();
    assert_eq!(row.columns()[0].type_(), &Type::UUID);
    assert_eq!(row.get::<_, Uuid>(0), id);
    let text = pg.simple_query("SELECT id FROM u").unwrap();
    let postgres::SimpleQueryMessage::Row(r) = &text[1] else {
        panic!("{text:?}")
    };
    assert_eq!(r.get(0), Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"));
}

/// SQL's own prepared statements (PLAN.md §M30 A7) by the extended
/// protocol and the simple one, apart from the protocol's.
#[test]
fn prepare_and_execute_with_a_real_driver() {
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute(
        "CREATE TABLE t (n INT PRIMARY KEY, s TEXT); \
         PREPARE put AS INSERT INTO t VALUES ($1, $2) RETURNING n; \
         PREPARE s0 AS SELECT n, s FROM t WHERE n = $1; \
         EXECUTE put(1, 'one')",
    )
    .unwrap();
    // Its parameters are typed by the statement's, its columns are there.
    let row = pg
        .query_one("EXECUTE put($1, $2)", &[&2i32, &"two"])
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), 2);
    let row = pg.query_one("EXECUTE s0(2)", &[]).unwrap();
    assert_eq!((row.get::<_, i32>(0), row.get::<_, &str>(1)), (2, "two"));
    let e = pg.query("EXECUTE absent", &[]).unwrap_err();
    assert_eq!(e.code().unwrap().code(), "26000");
    let row = pg
        .query_one(
            "SELECT statement, parameter_types, from_sql FROM pg_prepared_statements \
             WHERE name = 's0'",
            &[],
        )
        .unwrap();
    assert_eq!(
        row.get::<_, &str>(0),
        "PREPARE s0 AS SELECT n, s FROM t WHERE n = $1"
    );
    assert_eq!(row.get::<_, Vec<String>>(1), ["integer"]);
    assert!(row.get::<_, bool>(2));
    pg.batch_execute("DEALLOCATE ALL").unwrap();
    // (The protocol's own stay.)
    let own = pg.prepare("SELECT 1").unwrap();
    pg.batch_execute("DEALLOCATE ALL").unwrap();
    pg.query(&own, &[]).unwrap();
    assert!(pg.query("EXECUTE s0(2)", &[]).is_err());
}

/// `LISTEN` by a real driver: what comes is pushed while the connection
/// idles, and before the answer when it does not (PLAN.md §M30 A7).
#[test]
fn notifications_with_a_real_driver() {
    use postgres::fallible_iterator::FallibleIterator;
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let (mut a, mut b) = (
        Pg::connect(&url, NoTls).unwrap(),
        Pg::connect(&url, NoTls).unwrap(),
    );
    let most = std::time::Duration::from_secs(20);
    let pid: i64 = b.query_one("SELECT pg_backend_pid()", &[]).unwrap().get(0);
    a.batch_execute("LISTEN news").unwrap();
    // Idle, again and again, requests of its own between them.
    for i in 0..20 {
        let said = format!("n{i}");
        b.execute("SELECT pg_notify('news', $1)", &[&said]).unwrap();
        let n = {
            let mut all = a.notifications();
            all.timeout_iter(most).next().unwrap().expect("pushed")
        };
        assert_eq!((n.channel(), n.payload()), ("news", said.as_str()));
        assert_eq!(i64::from(n.process_id()), pid);
        if i % 3 == 0 {
            a.query_one("SELECT 1", &[]).unwrap();
        }
    }
    // In a transaction: after it.
    let mut t = a.transaction().unwrap();
    t.query_one("SELECT 1", &[]).unwrap();
    b.batch_execute("NOTIFY news, 'later'").unwrap();
    t.query_one("SELECT 1", &[]).unwrap();
    t.commit().unwrap();
    let n = a.notifications().timeout_iter(most).next().unwrap();
    assert_eq!(n.unwrap().payload(), "later");
    a.batch_execute("UNLISTEN *; NOTIFY news, 'unheard'")
        .unwrap();
    a.query_one("SELECT 1", &[]).unwrap();
    assert!(a.notifications().iter().next().unwrap().is_none());
    // The connection still ends.
    a.batch_execute("LISTEN news").unwrap();
    drop(a);
    b.batch_execute("NOTIFY news").unwrap();
}

/// Advisory locks by PostgreSQL's names, as a migration tool holds one
/// while it works (PLAN.md §M30 A7).
#[test]
fn advisory_locks_with_a_real_driver() {
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let (mut a, mut b) = (
        Pg::connect(&url, NoTls).unwrap(),
        Pg::connect(&url, NoTls).unwrap(),
    );
    let key = (7i64 << 32) + 9;
    a.execute("SELECT pg_advisory_lock($1)", &[&key]).unwrap();
    a.execute("SELECT pg_advisory_lock_shared(-1, 2)", &[])
        .unwrap();
    let taken = |c: &mut Pg| -> bool {
        c.query_one("SELECT pg_try_advisory_lock($1)", &[&key])
            .unwrap()
            .get(0)
    };
    assert!(!taken(&mut b));
    let found: Vec<(i64, i64, i64, String, bool)> = b
        .query(
            "SELECT classid::bigint, objid::bigint, objsubid::bigint, mode, \
             pid = (SELECT max(pid) FROM pg_stat_activity WHERE pid <> pg_backend_pid()) \
             FROM pg_locks WHERE locktype = 'advisory' AND granted ORDER BY 3",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();
    assert_eq!(
        found,
        [
            (7, 9, 1, "ExclusiveLock".into(), true),
            (4294967295, 2, 2, "ShareLock".into(), true)
        ]
    );
    // The connection's end lets go.
    drop(a);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !taken(&mut b) {
        assert!(std::time::Instant::now() < end, "never let go");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Ranges (PLAN.md §M30 A6): PostgreSQL's oids and binary form, both ways.
#[test]
fn ranges_through_a_real_driver() {
    use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
    use postgres::{Client as Pg, NoTls};

    #[derive(Debug, PartialEq, Clone)]
    struct Raw(Vec<u8>);

    impl<'a> FromSql<'a> for Raw {
        fn from_sql(
            _: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(Raw(raw.to_vec()))
        }
        fn accepts(_: &Type) -> bool {
            true
        }
    }

    impl ToSql for Raw {
        fn to_sql(
            &self,
            _: &Type,
            out: &mut postgres::types::private::BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            out.extend_from_slice(&self.0);
            Ok(IsNull::No)
        }
        fn accepts(_: &Type) -> bool {
            true
        }
        to_sql_checked!();
    }

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute("CREATE TABLE r (id INT PRIMARY KEY, i int4range, n numrange, l int4range[])")
        .unwrap();
    // `range_send` of [1,5): the lower bound held, two int4s.
    let int4 = |flags: u8, bounds: &[i32]| {
        let mut b = vec![flags];
        for x in bounds {
            b.extend_from_slice(&4i32.to_be_bytes());
            b.extend_from_slice(&x.to_be_bytes());
        }
        Raw(b)
    };
    let cases = [
        (int4(2, &[1, 5]), int4(2, &[1, 5]), "[1,5)"),
        // (1,5] comes back as [2,6).
        (int4(4, &[1, 5]), int4(2, &[2, 6]), "[2,6)"),
        (int4(1, &[]), int4(1, &[]), "empty"),
        (int4(8, &[5]), int4(8, &[5]), "(,5)"),
        (int4(16 | 2, &[5]), int4(16 | 2, &[5]), "[5,)"),
        (int4(8 | 16, &[]), int4(8 | 16, &[]), "(,)"),
    ];
    for (i, (sent, back, text)) in cases.iter().enumerate() {
        let id = i as i32;
        pg.execute("INSERT INTO r (id, i) VALUES ($1, $2)", &[&id, sent])
            .unwrap();
        let row = pg
            .query_one("SELECT i, i::text FROM r WHERE id = $1", &[&id])
            .unwrap();
        assert_eq!(row.columns()[0].type_(), &Type::INT4_RANGE);
        assert_eq!(&row.get::<_, Raw>(0), back, "{text}");
        assert_eq!(&row.get::<_, String>(1), text);
    }
    let row = pg
        .query_one(
            "SELECT numrange(1.5, 2), ARRAY[int4range(1, 5)], '[2024-01-01,2024-01-02)'::daterange",
            &[],
        )
        .unwrap();
    let types: Vec<&Type> = row.columns().iter().map(|c| c.type_()).collect();
    assert_eq!(
        types,
        [&Type::NUM_RANGE, &Type::INT4_RANGE_ARRAY, &Type::DATE_RANGE]
    );
    let n = row.get::<_, Raw>(0);
    pg.execute(
        "INSERT INTO r (id, n, l) VALUES (90, $1, $2)",
        &[&n, &row.get::<_, Raw>(1)],
    )
    .unwrap();
    let back = pg
        .query_one("SELECT n::text, l::text FROM r WHERE id = 90", &[])
        .unwrap();
    assert_eq!(back.get::<_, String>(0), "[1.5,2)");
    assert_eq!(back.get::<_, String>(1), "{\"[1,5)\"}");
    // Cut short, too long a bound, and bounds crossed.
    for bad in [
        Raw(vec![]),
        Raw(vec![2, 0, 0]),
        Raw(vec![2, 0, 0, 0, 9, 1]),
        int4(2, &[1]),
        int4(2, &[5, 1]),
    ] {
        let e = pg.query_one("SELECT $1::int4range", &[&bad]).unwrap_err();
        let code = e.code().unwrap().code().to_string();
        assert!(code == "22P03" || code == "22000", "{bad:?}: {code}");
    }
}

/// A vector over the wire (PLAN.md §M14.12 V2b): `to_regtype` finds the
/// type, and its text is pgvector's.  (The binary format is checked in
/// the protocol's unit tests; a driver that looks an unknown oid up in
/// `pg_type` through oid-typed parameters, as rust-postgres does, is not
/// served yet: PLAN.md §M14.12 V2b.)
#[test]
fn vector_over_the_wire() {
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute(
        "CREATE TABLE items (id INT PRIMARY KEY, embedding vector(3));
         INSERT INTO items VALUES (1, '[0.5,-1.25,3]'), (2, '[4,5,6]')",
    )
    .unwrap();
    let oid = pg
        .query_one(
            "SELECT to_regtype('vector'), to_regtype('pg_catalog.int4'), to_regtype('nope')",
            &[],
        )
        .unwrap();
    assert_eq!(oid.get::<_, Option<i64>>(0), Some(13_201));
    assert_eq!(oid.get::<_, Option<i64>>(1), Some(23));
    assert_eq!(oid.get::<_, Option<i64>>(2), None);
    let text = pg
        .simple_query("SELECT embedding FROM items ORDER BY embedding <-> '[4,5,5]'")
        .unwrap();
    let rows: Vec<_> = text
        .iter()
        .filter_map(|m| match m {
            postgres::SimpleQueryMessage::Row(r) => Some(r.get(0).unwrap().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(rows, ["[4,5,6]", "[0.5,-1.25,3]"]);
}

/// `tsvector` and `tsquery` as PostgreSQL drivers see them (PLAN.md §M14.21
/// T8): their oids (3614, 3615), their binary forms both ways — the bytes
/// PostgreSQL 18's `tsvectorsend` / `tsquerysend` give —, a malformed one
/// refused, and their text forms.
#[test]
fn text_search_types_through_a_real_driver() {
    use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
    use postgres::{Client as Pg, NoTls, error::SqlState};

    #[derive(Debug, PartialEq)]
    struct Raw(Vec<u8>);

    impl<'a> FromSql<'a> for Raw {
        fn from_sql(
            _: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(Raw(raw.to_vec()))
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::TS_VECTOR || *ty == Type::TSQUERY
        }
    }

    impl ToSql for Raw {
        fn to_sql(
            &self,
            _: &Type,
            out: &mut postgres::types::private::BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            out.extend_from_slice(&self.0);
            Ok(IsNull::No)
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::TS_VECTOR || *ty == Type::TSQUERY
        }
        to_sql_checked!();
    }

    fn hex(s: &str) -> Raw {
        Raw((0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect())
    }

    let addr = start(Config::trust());
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute("CREATE TABLE d (id INT PRIMARY KEY, tv tsvector, q tsquery)")
        .unwrap();
    // PostgreSQL 18's `tsvectorsend('a:1A,3 b:2')`, `tsquerysend('a & !b')`.
    let (v, q) = (
        hex("0000000261000002c0010003620000010002"),
        hex("000000040202020101000062000100006100"),
    );
    pg.execute("INSERT INTO d VALUES (1, $1, $2)", &[&v, &q])
        .unwrap();
    let row = pg.query_one("SELECT tv, q FROM d", &[]).unwrap();
    assert_eq!(row.columns()[0].type_(), &Type::TS_VECTOR);
    assert_eq!(row.columns()[1].type_(), &Type::TSQUERY);
    assert_eq!((row.get::<_, Raw>(0), row.get::<_, Raw>(1)), (v, q));
    let text = pg
        .simple_query("SELECT tv, q, format_type(3614, NULL), to_regtype('tsquery') FROM d")
        .unwrap();
    let postgres::SimpleQueryMessage::Row(r) = &text[1] else {
        panic!("{text:?}")
    };
    assert_eq!(
        (0..4).map(|i| r.get(i).unwrap()).collect::<Vec<_>>(),
        ["'a':1A,3 'b':2", "'a' & !'b'", "tsvector", "3615"]
    );
    // PostgreSQL's `a & (b & c)` (its `tsquerysend`), whose text form is
    // `'a' & 'b' & 'c'`: kept as that text gives it, PostgreSQL's
    // `a & b & c` (DOCS.md §8.22).
    let right = hex("0000000502020202010000630001000062000100006100");
    pg.execute("INSERT INTO d VALUES (2, NULL, $1)", &[&right])
        .unwrap();
    let row = pg
        .query_one("SELECT q, q::text FROM d WHERE id = 2", &[])
        .unwrap();
    assert_eq!(
        row.get::<_, Raw>(0),
        hex("0000000502020100006300020201000062000100006100")
    );
    assert_eq!(row.get::<_, String>(1), "'a' & 'b' & 'c'");
    // A malformed binary form: an operator without its operands.
    let e = pg
        .execute(
            "INSERT INTO d VALUES (3, NULL, $1)",
            &[&hex("000000010202")],
        )
        .unwrap_err();
    assert_eq!(e.code(), Some(&SqlState::INVALID_BINARY_REPRESENTATION));
}

/// The same values through nucleus's own protocol, whose sessions do not
/// have this module: a registered type the driver does not know, its
/// name and its binary form — for `tsvector` and `tsquery` their text —,
/// and a text parameter where one is stored.
#[test]
fn text_search_types_through_nucleus_protocol() {
    use nucleus_client::{Client, Config as Ncp, Value};
    use postgres::{Client as Pg, NoTls};

    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let (pg_at, ncp_at) = (
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let (pg_addr, ncp_addr) = (pg_at.local_addr().unwrap(), ncp_at.local_addr().unwrap());
    let other = db.clone();
    std::thread::spawn(move || serve_front_end(Arc::new(Pg), pg_at, other, Config::trust()));
    std::thread::spawn(move || {
        serve_front_end(Arc::new(nucleus_server::Ncp), ncp_at, db, Config::trust())
    });
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        pg_addr.ip(),
        pg_addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    pg.batch_execute(
        "CREATE TABLE d (id INT PRIMARY KEY, tv tsvector, q tsquery);
         INSERT INTO d VALUES (1, to_tsvector('english', 'The cats sat'), 'cat & !dog')",
    )
    .unwrap();
    let mut nc = Client::connect(Ncp {
        host: "127.0.0.1".into(),
        port: ncp_addr.port(),
        ..Ncp::default()
    })
    .unwrap();
    nc.rows(
        "INSERT INTO d VALUES (2, $1, NULL)",
        &[Value::Text("a:1 b:2".into())],
    )
    .unwrap();
    let rows = nc.rows("SELECT tv, q FROM d ORDER BY id", &[]).unwrap();
    let other = |name: &str, text: &str| Value::Other {
        type_name: name.into(),
        bytes: text.as_bytes().to_vec(),
    };
    assert_eq!(
        rows,
        [
            vec![
                other("tsvector", "'cat':2 'sat':3"),
                other("tsquery", "'cat' & !'dog'")
            ],
            vec![other("tsvector", "'a':1 'b':2"), Value::Null],
        ]
    );
}

/// `COPY … FROM STDIN` through a real PostgreSQL driver (PLAN.md §M14.11
/// L5): text and CSV, an error that stores nothing, and the connection
/// going on after it.
#[test]
fn copy_from_stdin_with_a_real_driver() {
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::default());
    let mut db = Pg::connect(
        &format!(
            "host=127.0.0.1 port={} user=nucleus password=nucleus",
            addr.port()
        ),
        NoTls,
    )
    .unwrap();
    db.batch_execute("CREATE TABLE cp (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    let mut w = db.copy_in("COPY cp FROM STDIN").unwrap();
    w.write_all(b"1\tone\n2\t\\N\n").unwrap();
    assert_eq!(w.finish().unwrap(), 2);
    let mut w = db
        .copy_in("COPY cp (id, name) FROM STDIN WITH (FORMAT csv, HEADER)")
        .unwrap();
    w.write_all(b"id,name\n3,\"a, b\"\n").unwrap();
    assert_eq!(w.finish().unwrap(), 1);
    let mut w = db.copy_in("COPY cp FROM STDIN").unwrap();
    w.write_all(b"4\tx\n1\tdup\n").unwrap();
    let e = w.finish().unwrap_err();
    assert_eq!(e.code().unwrap().code(), "23505");
    let rows = db
        .query("SELECT id, name FROM cp ORDER BY id", &[])
        .unwrap();
    let got: Vec<(i32, Option<String>)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(
        got,
        vec![(1, Some("one".into())), (2, None), (3, Some("a, b".into()))]
    );
}

/// `COPY … TO STDOUT` through a real PostgreSQL driver: the data as
/// `CopyOut`, text and CSV, then `CopyDone`; an error during it, and the
/// connection going on after it.
#[test]
fn copy_to_stdout_with_a_real_driver() {
    use postgres::{Client as Pg, NoTls};
    let addr = start(Config::default());
    let mut db = Pg::connect(
        &format!(
            "host=127.0.0.1 port={} user=nucleus password=nucleus",
            addr.port()
        ),
        NoTls,
    )
    .unwrap();
    db.batch_execute(
        "CREATE TABLE co (id INT PRIMARY KEY, name TEXT); \
         INSERT INTO co VALUES (1, 'one'), (2, NULL), (3, 'a, b')",
    )
    .unwrap();
    let mut out = String::new();
    db.copy_out("COPY co TO STDOUT")
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out, "1\tone\n2\t\\N\n3\ta, b\n");
    out.clear();
    db.copy_out("COPY (SELECT name, id FROM co WHERE id > 1) TO STDOUT (FORMAT csv, HEADER)")
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out, "name,id\n,2\n\"a, b\",3\n");
    // A row sent, then the error.
    let failed = match db.copy_out("COPY (SELECT 1 / (id - 2) FROM co) TO STDOUT") {
        Err(_) => true,
        Ok(mut r) => r.read_to_string(&mut String::new()).is_err(),
    };
    assert!(failed);
    let n: i64 = db.query_one("SELECT count(*) FROM co", &[]).unwrap().get(0);
    assert_eq!(n, 3);
}

/// A row value through a real PostgreSQL driver: typed `record` (2249),
/// as text `record_out`'s.
#[test]
fn a_record_with_a_real_driver() {
    use postgres::{Client as Pg, NoTls, SimpleQueryMessage};
    let addr = start(Config::default());
    let mut db = Pg::connect(
        &format!(
            "host=127.0.0.1 port={} user=nucleus password=nucleus",
            addr.port()
        ),
        NoTls,
    )
    .unwrap();
    let st = db.prepare("SELECT ROW(1, 'a b', NULL)").unwrap();
    assert_eq!(st.columns()[0].type_(), &postgres::types::Type::RECORD);
    let msgs = db.simple_query("SELECT ROW(1, 'a b', NULL)").unwrap();
    let SimpleQueryMessage::Row(row) = &msgs[1] else {
        panic!("a row: {:?}", msgs.len())
    };
    assert_eq!(row.get(0), Some("(1,\"a b\",)"));
}

/// A client's bytes, and what the server wrote back.
struct Bytes {
    input: std::io::Cursor<Vec<u8>>,
    output: Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Read for Bytes {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for Bytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Found by fuzzing (PLAN.md §M14.29 S2): a Bind whose count of formats
/// or parameters is negative was taken as a vast one (a panic); now it
/// is a protocol error, and the connection goes on.  Served over a byte
/// stream (`handle_stream`), no socket.
#[test]
fn a_negative_count_is_a_protocol_error() {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let mut startup = 196_608i32.to_be_bytes().to_vec();
    startup.extend_from_slice(b"user\0nucleus\0\0");
    let mut input = ((startup.len() + 4) as i32).to_be_bytes().to_vec();
    input.extend_from_slice(&startup);
    input.extend(message(b'P', b"\0SELECT $1::int\0\0\0"));
    for counts in [[0xFF, 0xFF, 0, 0], [0, 0, 0x80, 0]] {
        let mut bind = b"\0\0".to_vec();
        bind.extend_from_slice(&counts);
        input.extend(message(b'B', &bind));
        input.extend(message(b'S', b""));
    }
    input.extend(message(b'Q', b"SELECT 42\0"));
    input.extend(message(b'X', b""));
    let output = Arc::new(std::sync::Mutex::new(Vec::new()));
    let client = Bytes {
        input: std::io::Cursor::new(input),
        output: output.clone(),
    };
    nucleus_pg_compat::handle_stream(Box::new(client), db, &Config::trust(), 1).unwrap();
    let out = output.lock().unwrap().clone();
    let text = String::from_utf8_lossy(&out);
    assert_eq!(text.matches("08P01").count(), 2, "{text}");
    assert!(text.contains("42"), "{text}");
}

/// The login deadline (`Config::login_timeout`, PostgreSQL's
/// `authentication_timeout`; PLAN.md bug hunt 4): a connection that says
/// nothing is ended when it runs out; one logged in idles past it.
#[test]
fn the_login_deadline_ends_the_silent_not_the_logged_in() {
    use postgres::{Client as Pg, NoTls};

    let limit = std::time::Duration::from_millis(800);
    let addr = start(Config {
        login_timeout: Some(limit),
        ..Config::trust()
    });
    let t0 = std::time::Instant::now();
    let mut silent = TcpStream::connect(addr).unwrap();
    let url = format!(
        "host={} port={} user=test dbname=nucleus",
        addr.ip(),
        addr.port()
    );
    let mut pg = Pg::connect(&url, NoTls).unwrap();
    std::thread::sleep(limit * 3);
    let row = pg.query_one("SELECT 1::int4", &[]).unwrap();
    assert_eq!(row.get::<_, i32>(0), 1);
    silent
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    let ended = !matches!(silent.read(&mut [0u8; 1]), Ok(n) if n > 0);
    assert!(ended && t0.elapsed() < limit * 6, "{:?}", t0.elapsed());
}

/// A `CancelRequest` stops the statement that runs, by the session's key
/// alone; one that finds none running stops nothing, the next neither.
#[test]
fn a_running_statement_is_cancelled() {
    let addr = start(Config::trust());
    let url = format!(
        "host=127.0.0.1 port={} user=nucleus dbname=nucleus",
        addr.port()
    );
    let mut c = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let token = c.cancel_token();
    const LONG: &str = "SELECT count(*) FROM generate_series(1, 1000000) a, \
                        generate_series(1, 1000000) b WHERE a <> b";
    // Simple, then extended.
    for simple in [true, false] {
        let t = token.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            t.cancel_query(postgres::NoTls).unwrap();
        });
        let e = if simple {
            c.batch_execute(LONG).unwrap_err()
        } else {
            c.query(LONG, &[]).unwrap_err()
        };
        assert_eq!(e.code().unwrap().code(), "57014", "{e}");
        t.join().unwrap();
        assert_eq!(c.query_one("SELECT 1", &[]).unwrap().get::<_, i32>(0), 1);
    }
    // Between two statements: the next is not stopped for it.
    let ask = move |session: i32, key: i32| {
        let mut raw = TcpStream::connect(addr).unwrap();
        let mut m = 16i32.to_be_bytes().to_vec();
        for word in [80_877_102, session, key] {
            m.extend_from_slice(&word.to_be_bytes());
        }
        (raw.write_all(&m), raw).1
    };
    let mut s = TcpStream::connect(addr).unwrap();
    let mut hello = 196_608i32.to_be_bytes().to_vec();
    hello.extend_from_slice(b"user\0nucleus\0\0");
    let mut m = ((hello.len() + 4) as i32).to_be_bytes().to_vec();
    m.extend_from_slice(&hello);
    s.write_all(&m).unwrap();
    // The answer's messages up to ReadyForQuery.
    let ready = |s: &mut TcpStream| {
        let mut all = Vec::new();
        loop {
            let mut head = [0; 5];
            s.read_exact(&mut head).unwrap();
            let n = i32::from_be_bytes(head[1..].try_into().unwrap());
            let mut body = vec![0; n as usize - 4];
            s.read_exact(&mut body).unwrap();
            if head[0] == b'Z' {
                return all;
            }
            all.push((head[0], body));
        }
    };
    let k = ready(&mut s).into_iter().find(|m| m.0 == b'K').unwrap().1;
    let word = |at: usize| i32::from_be_bytes(k[at..at + 4].try_into().unwrap());
    let (id, key) = (word(0), word(4));
    for i in 0..200 {
        // As libpq, its end waited for.
        assert_eq!(ask(id, key).read(&mut [0; 1]).unwrap(), 0);
        s.write_all(&message(b'Q', b"SELECT 1\0")).unwrap();
        assert!(ready(&mut s).iter().all(|m| m.0 != b'E'), "{i}");
    }
    // A connection made before a statement began, its request sent while
    // that runs: not meant for it.
    let mut early = TcpStream::connect(addr).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    s.write_all(&message(
        b'Q',
        b"SELECT count(*) FROM generate_series(1, 3000) a, generate_series(1, 3000) b\0",
    ))
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let mut m = 16i32.to_be_bytes().to_vec();
    for word in [80_877_102, id, key] {
        m.extend_from_slice(&word.to_be_bytes());
    }
    early.write_all(&m).unwrap();
    assert_eq!(early.read(&mut [0; 1]).unwrap(), 0);
    assert!(ready(&mut s).iter().all(|m| m.0 != b'E'));
    // Another session's key does not stop this one's.  (The raw session's,
    // whose request's end is waited for: `postgres` returns before the
    // server has it, and it would stop the session's next statement.)
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(ask(id, key).read(&mut [0; 1]).unwrap(), 0);
        s.write_all(&message(b'Q', b"SELECT 1\0")).unwrap();
        assert!(ready(&mut s).iter().all(|m| m.0 != b'E'));
    });
    let n: i64 = c
        .query_one(
            "SELECT count(*) FROM generate_series(1, 3000) a, generate_series(1, 3000) b",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 9_000_000);
    t.join().unwrap();
    // A wrong key: closed, nothing stopped.
    assert_eq!(ask(1, 0x6e75_636c).read(&mut [0; 1]).unwrap(), 0);
    c.batch_execute("SELECT 1").unwrap();
}

/// A statement whose client went away is stopped (`Config::client_check`,
/// gh #68), what it wrote is not kept, and its session ends.
#[test]
fn a_statement_stops_when_its_client_is_gone() {
    let every = std::time::Duration::from_millis(100);
    let addr = start(Config {
        client_check: Some(every),
        ..Config::trust()
    });
    let url = format!(
        "host=127.0.0.1 port={} user=nucleus dbname=nucleus",
        addr.port()
    );
    let mut watching = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    watching.batch_execute("CREATE TABLE t (id int)").unwrap();
    let mut s = TcpStream::connect(addr).unwrap();
    let mut hello = 196_608i32.to_be_bytes().to_vec();
    hello.extend_from_slice(b"user\0nucleus\0\0");
    let mut m = ((hello.len() + 4) as i32).to_be_bytes().to_vec();
    m.extend_from_slice(&hello);
    m.extend_from_slice(&message(
        b'Q',
        b"INSERT INTO t SELECT count(*)::int FROM generate_series(1, 100000000000)\0",
    ));
    s.write_all(&m).unwrap();
    let mut sessions = || {
        watching
            .query_one("SELECT count(*) FROM nc_catalog.sessions", &[])
            .unwrap()
            .get::<_, i64>(0)
    };
    std::thread::sleep(every * 6);
    assert_eq!(sessions(), 2, "it runs while its client is there");
    drop(s);
    let t0 = std::time::Instant::now();
    while sessions() != 1 {
        assert!(t0.elapsed() < std::time::Duration::from_secs(20));
        std::thread::sleep(every / 5);
    }
    let n = watching.query_one("SELECT count(*) FROM t", &[]).unwrap();
    assert_eq!(n.get::<_, i64>(0), 0);
}

/// `pg_stat_activity`, `pg_cancel_backend` and `pg_terminate_backend`
/// (gh #69), by the process id the client was told.
#[test]
fn sessions_are_seen_and_stopped_by_their_process_ids() {
    use std::time::{Duration, Instant};
    let addr = start(Config::trust());
    let connect = || {
        let url = format!(
            "host=127.0.0.1 port={} user=nucleus dbname=nucleus",
            addr.port()
        );
        postgres::Client::connect(&url, postgres::NoTls).unwrap()
    };
    let (mut watching, mut c) = (connect(), connect());
    let pid: i64 = c.query_one("SELECT pg_backend_pid()", &[]).unwrap().get(0);
    let mine: i64 = watching
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    assert_ne!(pid, mine);
    let mut state = |want: &str| {
        let t0 = Instant::now();
        loop {
            let r = watching
                .query_one(
                    "SELECT state, query FROM pg_stat_activity WHERE pid = $1",
                    &[&pid],
                )
                .unwrap();
            if r.get::<_, String>(0) == want {
                return r.get::<_, String>(1);
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "{want}: {r:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    c.batch_execute("BEGIN").unwrap();
    assert_eq!(state("idle in transaction"), "BEGIN");
    c.batch_execute("SELECT 1 / 0").unwrap_err();
    state("idle in transaction (aborted)");
    c.batch_execute("ROLLBACK").unwrap();
    const LONG: &str = "SELECT count(*) FROM generate_series(1, 1000000) a, \
                        generate_series(1, 1000000) b WHERE a <> b";
    let call = |f: &str, pid: i64| {
        connect()
            .query_one(&format!("SELECT {f}({pid})"), &[])
            .unwrap()
            .get::<_, bool>(0)
    };
    let t = std::thread::spawn(move || {
        let e = c.batch_execute(LONG).unwrap_err();
        (c, e)
    });
    assert_eq!(state("active"), LONG);
    assert!(call("pg_cancel_backend", pid));
    let (mut c, e) = t.join().unwrap();
    assert_eq!(e.code().unwrap().code(), "57014", "{e}");
    // Ended as it idles: its connection closed, and there is none of that
    // number.
    assert!(call("pg_terminate_backend", pid));
    assert!(c.batch_execute("SELECT 1").is_err());
    let t0 = Instant::now();
    while call("pg_terminate_backend", pid) {
        assert!(t0.elapsed() < Duration::from_secs(20));
    }
    // At a statement: that is answered with 57P01 first.  (Read off the
    // wire: `postgres` may tell of the closed connection instead.)
    let mut raw = Client::connect(addr, None).unwrap();
    let pid: i64 = raw.run("SELECT pg_backend_pid()").unwrap().unwrap()[0][0]
        .as_ref()
        .unwrap()
        .parse()
        .unwrap();
    let t = std::thread::spawn(move || (raw.run(LONG).unwrap_err().code, raw));
    let t0 = Instant::now();
    while watching
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE pid = $1 AND state = 'active'",
            &[&pid],
        )
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(t0.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(call("pg_terminate_backend", pid));
    let (code, mut raw) = t.join().unwrap();
    assert_eq!(code, "57P01");
    assert_eq!(raw.s.read(&mut [0; 1]).unwrap(), 0, "closed after it");
}

/// The `search_path` a client connects with is the session's, and what
/// `RESET` and `DISCARD ALL` go back to (§M30 A3).
#[test]
fn a_session_starts_with_the_search_path_asked_for() {
    let addr = start(Config::trust());
    let connect = |options: &str| {
        postgres::Client::connect(
            &format!("host=127.0.0.1 port={} user=nucleus {options}", addr.port()),
            postgres::NoTls,
        )
        .unwrap()
    };
    connect("")
        .batch_execute(
            "CREATE SCHEMA app; CREATE TABLE app.t (id int); CREATE TABLE t (id int); \
             INSERT INTO app.t VALUES (1), (2)",
        )
        .unwrap();
    let mut c = connect("options='-c search_path=app'");
    // (The same text as a prepared statement, under each path.)
    let count = "SELECT count(*) FROM t";
    let n = |c: &mut postgres::Client| -> i64 { c.query_one(count, &[]).unwrap().get(0) };
    assert_eq!(n(&mut c), 2);
    c.batch_execute("SET search_path TO public").unwrap();
    assert_eq!(n(&mut c), 0);
    c.batch_execute("RESET search_path").unwrap();
    assert_eq!(n(&mut c), 2);
    c.batch_execute("SET search_path TO public").unwrap();
    c.batch_execute("DISCARD ALL").unwrap();
    assert_eq!(n(&mut c), 2);
    let path: String = c.query_one("SHOW search_path", &[]).unwrap().get(0);
    assert_eq!(path, "app");
    let e = c
        .batch_execute("INSERT INTO app.nope VALUES (1)")
        .unwrap_err();
    assert_eq!(
        e.as_db_error().unwrap().message(),
        "relation \"app.nope\" does not exist"
    );
}

/// A client that asks for a read-only session as it connects has one, or
/// no session (gh #71).
#[test]
fn a_session_starts_read_only_when_asked_to() {
    let addr = start(Config::trust());
    let connect = |options: &str| {
        postgres::Client::connect(
            &format!("host=127.0.0.1 port={} user=nucleus {options}", addr.port()),
            postgres::NoTls,
        )
    };
    connect("")
        .unwrap()
        .batch_execute("CREATE TABLE ro (id int)")
        .unwrap();
    for options in [
        "options='-c default_transaction_read_only=on'",
        "options='-cstatement_timeout=0 --default-transaction-read-only=on'",
    ] {
        let mut c = connect(options).unwrap();
        let e = c.batch_execute("INSERT INTO ro VALUES (1)").unwrap_err();
        assert_eq!(e.code().unwrap().code(), "25006", "{options}");
        let on: String = c
            .query_one("SHOW transaction_read_only", &[])
            .unwrap()
            .get(0);
        assert_eq!(on, "on");
        c.batch_execute("BEGIN READ WRITE; INSERT INTO ro VALUES (1); COMMIT")
            .unwrap();
    }
    let e = connect("options='-c default_transaction_read_only=perhaps'")
        .err()
        .expect("no session");
    assert_eq!(e.code().unwrap().code(), "22023");
}
