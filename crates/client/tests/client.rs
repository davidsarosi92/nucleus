// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! The Rust driver against an in-process nucleus server: types both ways,
//! parameters, errors, transactions, and the slt suite over the nucleus
//! protocol (PLAN.md §M14.7 "done when").

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_client::{Client, Config, Error, Format, TxnStatus, Type, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::serve;
use nucleus_testkit::slt::{Cell, Connection, SqlError, run_script};

fn start(password: Option<&str>) -> SocketAddr {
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
    let config = match password {
        Some(pw) => nucleus_server::Config::password(nucleus_server::DEFAULT_USER, pw),
        // The defaults on both sides: user and password `nucleus`.
        None => nucleus_server::Config::default(),
    };
    std::thread::spawn(move || serve(listener, db, config));
    addr
}

fn config(addr: SocketAddr) -> Config {
    Config {
        host: addr.ip().to_string(),
        port: addr.port(),
        ..Config::default()
    }
}

#[test]
fn typed_values_both_ways() {
    let mut c = Client::connect(config(start(None))).unwrap();
    assert!(c.server_version().starts_with("nucleus "));
    c.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, n NUMERIC(10, 2), d DATE, ts TIMESTAMPTZ, iv INTERVAL, tags TEXT[], ok BOOLEAN, f FLOAT)",
        &[],
    )
    .unwrap();
    let params = [
        Value::Integer(1),
        Value::Numeric {
            mantissa: 12345,
            scale: 2,
        },
        Value::Date(8766), // 2024-01-01
        Value::TimestampTz(757_382_400_000_000),
        Value::Interval {
            months: 1,
            days: 2,
            micros: 3_000_000,
        },
        Value::Array(vec![Value::from("a"), Value::Null]),
        Value::Bool(true),
        Value::Float(0.5),
    ];
    let r = c
        .execute(
            "INSERT INTO t VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &params,
        )
        .unwrap();
    assert_eq!((r.command.as_str(), r.count), ("INSERT", 1));
    let r = c.execute("SELECT * FROM t", &[]).unwrap();
    assert_eq!(r.columns[1].ty, Type::Numeric);
    assert_eq!(r.columns[5].ty, Type::Array(Box::new(Type::Text)));
    assert_eq!(r.rows, vec![params.to_vec()]);
    assert_eq!(r.rows[0][2].to_string(), "2024-01-01");
    assert_eq!(r.rows[0][1].to_string(), "123.45");
    // Text parameters are parsed where a type is needed.
    let rows = c
        .rows(
            "SELECT d + 1, n * 2 FROM t WHERE d = $1",
            &[Value::from("2024-01-01")],
        )
        .unwrap();
    assert_eq!(
        rows,
        vec![vec![
            Value::Date(8767),
            Value::Numeric {
                mantissa: 24690,
                scale: 2
            }
        ]]
    );
    // Text results.
    let r = c.query("SELECT ts, iv FROM t", &[], Format::Text).unwrap();
    let rows = &r[0].as_ref().unwrap().rows;
    assert_eq!(
        rows[0],
        vec![
            Value::from("2024-01-01 00:00:00+00"),
            Value::from("1 mon 2 days 00:00:03")
        ]
    );
}

/// A value's `Display` is the text the server writes (gh #65), and an
/// array's reads back as the same array.
#[test]
fn values_as_the_server_writes_them() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("SET TIME ZONE 'UTC'", &[]).unwrap();
    for x in [
        r#"ARRAY['a,b', 'c', NULL, 'NULL', '', 'null', ' x', 'a b', 'q"q', 'b\\b', '{x}', 'é', 'NULLS']"#,
        r#"ARRAY['nb sp', 'id　sp', E'tab\tx', E'line\nx']"#,
        r#"CAST(ARRAY[] AS text[])"#,
        r#"ARRAY[1, NULL, 3]"#,
        r#"ARRAY[1.5, 1e20]"#,
        r#"ARRAY[true, false]"#,
        r#"ARRAY[TIMESTAMP '2024-01-02 03:04:05.5']"#,
        r#"ARRAY[INTERVAL '1 day 2 hours']"#,
        r#"ARRAY[CAST('\\x00ff' AS bytea)]"#,
        r#"INTERVAL '14 mons 2 days 11.0455 seconds'"#,
        r#"INTERVAL '0'"#,
        r#"INTERVAL '1 year 1 mon 1 day'"#,
        r#"INTERVAL '-1 year 2 mons 3 days'"#,
        r#"INTERVAL '-1 day 02:03:04'"#,
        r#"INTERVAL '1 mon -1 day -00:00:00.5'"#,
        r#"INTERVAL '-13 mons'"#,
        r#"INTERVAL '100 hours'"#,
        r#"CAST(1e300 AS float8)"#,
        r#"CAST(1e15 AS float8)"#,
        r#"CAST(123456789012345 AS float8)"#,
        r#"CAST(0.1 AS float8)"#,
        r#"CAST(-0.0001 AS float8)"#,
        r#"CAST(0.00001 AS float8)"#,
        r#"CAST(1.0 / 3 AS float8)"#,
        r#"CAST(100 AS float8)"#,
        r#"CAST('Infinity' AS float8)"#,
        r#"CAST('-Infinity' AS float8)"#,
        r#"CAST('NaN' AS float8)"#,
        r#"CAST('-0' AS float8)"#,
        r#"CAST(1234567 AS real)"#,
        r#"CAST(123456.7 AS real)"#,
        r#"CAST(0.1 AS real)"#,
        r#"CAST(100 AS real)"#,
        r#"DATE '0044-03-15 BC'"#,
        r#"DATE '2024-02-29'"#,
        r#"TIMESTAMP '0044-03-15 01:02:03 BC'"#,
        r#"TIMESTAMP '10000-01-01 00:00:00.25'"#,
        r#"TIME '24:00:00'"#,
        r#"CAST('[1,0.5,1e10,1e-7]' AS vector(4))"#,
        r#"CAST('{1:0.5,3:1e10}/4' AS sparsevec(4))"#,
        r#"CAST(-0.050 AS numeric(5, 3))"#,
    ] {
        let r = c
            .execute(&format!("SELECT {x}, CAST({x} AS text)"), &[])
            .unwrap_or_else(|e| panic!("{x}: {e}"));
        let row = &r.rows[0];
        assert_eq!(row[0].to_string(), row[1].to_string(), "{x}");
        if let (Value::Array(_), Type::Array(of)) = (&row[0], &r.columns[0].ty)
            && **of == Type::Text
        {
            let back = c
                .execute(
                    "SELECT CAST($1 AS text[])",
                    &[Value::from(row[0].to_string())],
                )
                .unwrap();
            assert_eq!(back.rows[0][0], row[0], "{x}");
        }
    }
    let least = Value::Interval {
        months: 0,
        days: 0,
        micros: i64::MIN,
    };
    assert_eq!(least.to_string(), "-2562047788:00:54.775808");
}

#[test]
fn errors_statements_and_transactions() {
    let mut c = Client::connect(config(start(None))).unwrap();
    let r = c
        .query(
            "SELECT 1; SELECT * FROM nosuch; SELECT 2",
            &[],
            Format::Typed,
        )
        .unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[1].as_ref().unwrap_err().code, "42P01");
    match c.execute("SELECT 1/0", &[]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "22012"),
        other => panic!("{other:?}"),
    }
    assert!(c.execute("SELECT $1; SELECT 2", &[Value::Int(1)]).is_err());
    c.execute("BEGIN", &[]).unwrap();
    assert_eq!(c.status(), TxnStatus::InBlock);
    let _ = c.execute("SELECT 1/0", &[]);
    assert_eq!(c.status(), TxnStatus::Failed);
    c.execute("ROLLBACK", &[]).unwrap();
    assert_eq!(c.status(), TxnStatus::Idle);
    c.close().unwrap();
}

#[test]
fn passwords() {
    let addr = start(Some("pw"));
    assert!(matches!(Client::connect(config(addr)), Err(Error::Server(e)) if e.code == "28P01"));
    let wrong_user = Client::connect(Config {
        user: "someone".into(),
        password: Some("pw".into()),
        ..config(addr)
    });
    assert!(matches!(wrong_user, Err(Error::Server(e)) if e.code == "28P01"));
    let mut c = Client::connect(Config {
        password: Some("pw".into()),
        ..config(addr)
    })
    .unwrap();
    assert_eq!(
        c.rows("SELECT 1", &[]).unwrap(),
        vec![vec![Value::Integer(1)]]
    );
}

/// The slt connection over the nucleus protocol (text results, as the
/// scripts compare text).
struct Ncp(Client);

impl Connection for Ncp {
    fn run(&mut self, sql: &str) -> Result<Option<Vec<Vec<Cell>>>, SqlError> {
        let mut replies = self.0.query(sql, &[], Format::Text).expect("connection");
        match replies.pop() {
            Some(Ok(r)) if r.has_rows => Ok(Some(
                r.rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|v| match v {
                                Value::Null => None,
                                Value::Text(s) => Some(s),
                                v => Some(v.to_string()),
                            })
                            .collect()
                    })
                    .collect(),
            )),
            Some(Ok(_)) | None => Ok(None),
            Some(Err(e)) => Err(SqlError {
                code: e.code,
                message: e.message,
            }),
        }
    }
}

#[test]
fn sql_scripts_over_the_nucleus_protocol() {
    let mut failures = Vec::new();
    let scripts = nucleus_testkit::core_scripts();
    for (name, script) in scripts.iter().filter(|(n, _)| nucleus_testkit::picked(n)) {
        let addr = start(None);
        let mut connect =
            || -> Box<dyn Connection> { Box::new(Ncp(Client::connect(config(addr)).unwrap())) };
        failures.extend(run_script(script, name, &mut connect));
    }
    assert!(scripts.len() >= 19);
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn uuid_both_ways() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE TABLE u (id UUID PRIMARY KEY, n INT)", &[])
        .unwrap();
    let id = [
        0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd, 0x38, 0x0a,
        0x11,
    ];
    c.execute("INSERT INTO u VALUES ($1, 1)", &[Value::Uuid(id)])
        .unwrap();
    let r = c
        .execute("SELECT id, id::text, gen_random_uuid() FROM u", &[])
        .unwrap();
    assert_eq!(r.columns[0].ty, Type::Uuid);
    assert_eq!(r.rows[0][0], Value::Uuid(id));
    assert_eq!(
        r.rows[0][1],
        Value::from("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
    );
    assert_eq!(
        r.rows[0][0].to_string(),
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"
    );
    assert!(matches!(r.rows[0][2], Value::Uuid(b) if b[6] >> 4 == 4));
    // A text parameter is parsed where a uuid is needed.
    let r = c
        .execute(
            "SELECT n FROM u WHERE id = $1",
            &[Value::from("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11")],
        )
        .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Integer(1)]]);
    // A registered type the server does not know is refused.
    let err = c
        .execute(
            "SELECT $1::text",
            &[Value::Other {
                type_name: "nosuch".into(),
                bytes: vec![1],
            }],
        )
        .unwrap_err();
    assert!(matches!(err, Error::Server(e) if e.code == "42704"));
}

/// The types of §M14.26, in their native forms (protocol version 3):
/// read back, and sent as parameters.
#[test]
fn core_types_both_ways() {
    use std::net::IpAddr;
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE TYPE mood AS ENUM ('sad', 'happy')", &[])
        .unwrap();
    c.execute(
        "CREATE TABLE k (s SMALLINT, i INTEGER, b BIGINT, r REAL, bin BYTEA, t TIME, \
         ch CHAR(3), ip INET, net CIDR, m mood)",
        &[],
    )
    .unwrap();
    let ip: IpAddr = "10.1.2.3".parse().unwrap();
    let v6: IpAddr = "2001:db8::".parse().unwrap();
    let params = [
        Value::SmallInt(-2),
        Value::Integer(70_000),
        Value::Int(1 << 40),
        Value::Real(0.1),
        Value::Bytes(vec![0, 0xff, 7]),
        Value::Time(45_296_500_000), // 12:34:56.5
        Value::from("ab"),
        Value::Inet { addr: ip, bits: 8 },
        Value::Cidr { addr: v6, bits: 32 },
        Value::from("happy"),
    ];
    c.execute(
        "INSERT INTO k VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        &params,
    )
    .unwrap();
    let r = c.execute("SELECT * FROM k", &[]).unwrap();
    let types: Vec<Type> = r.columns.iter().map(|c| c.ty.clone()).collect();
    assert_eq!(
        types,
        [
            Type::SmallInt,
            Type::Integer,
            Type::Int,
            Type::Real,
            Type::Bytea,
            Type::Time,
            Type::Char,
            Type::Inet,
            Type::Cidr,
            Type::Enum("mood".into()),
        ]
    );
    let mut want = params.to_vec();
    want[6] = Value::from("ab "); // padded
    assert_eq!(r.rows, vec![want]);
    let shown: Vec<String> = r.rows[0].iter().map(|v| v.to_string()).collect();
    assert_eq!(
        shown,
        [
            "-2",
            "70000",
            "1099511627776",
            "0.1",
            "\\x00ff07",
            "12:34:56.5",
            "ab ",
            "10.1.2.3/8",
            "2001:db8::/32",
            "happy"
        ]
    );
    // Text parameters are parsed where these types are needed; arrays.
    let r = c
        .execute(
            "SELECT count(*) FROM k WHERE t = $1 AND ip <<= $2 AND bin = $3 AND m = $4",
            &[
                Value::from("12:34:56.5"),
                Value::from("10.0.0.0/8"),
                Value::from("\\x00ff07"),
                Value::from("happy"),
            ],
        )
        .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Int(1)]]);
    let r = c
        .execute(
            "SELECT ARRAY[1::smallint, 2], ARRAY[$1::real]",
            &[Value::Real(1.5)],
        )
        .unwrap();
    assert_eq!(
        r.rows[0],
        [
            Value::Array(vec![Value::Integer(1), Value::Integer(2)]),
            Value::Array(vec![Value::Real(1.5)])
        ]
    );
    // A cidr parameter with host bits is refused.
    let err = c
        .execute("SELECT $1::cidr", &[Value::Cidr { addr: ip, bits: 8 }])
        .unwrap_err();
    assert!(matches!(err, Error::Server(e) if e.code == "22P02"));
}

/// One typed query by hand at protocol `version`: the version the server
/// welcomed with, and the bodies of the Columns and the first Row.
fn raw_query(version: u16, sql: &str) -> (u16, Vec<u8>, Vec<u8>) {
    let frames = raw_frames(version, sql);
    let find = |k: u8| frames.iter().find(|f| f.0 == k).unwrap().1.clone();
    let welcome = find(b'W');
    (
        u16::from_le_bytes([welcome[0], welcome[1]]),
        find(b'C'),
        find(b'D'),
    )
}

/// The frames a client of `version` (below 4: the password in Hello) gets
/// for `sql`, through Ready after it.
fn raw_frames(version: u16, sql: &str) -> Vec<(u8, Vec<u8>)> {
    use std::io::{Read, Write};
    let addr = start(None);
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let frame = |kind: u8, body: &[u8]| {
        let mut f = vec![kind];
        f.extend_from_slice(&(body.len() as u32).to_le_bytes());
        f.extend_from_slice(body);
        f
    };
    let string = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    let mut hello = version.to_le_bytes().to_vec();
    for part in ["nucleus", "", "nucleus", "test"] {
        string(&mut hello, part);
    }
    s.write_all(&frame(b'H', &hello)).unwrap();
    let mut query = Vec::new();
    string(&mut query, sql);
    query.push(0); // typed
    query.extend_from_slice(&0u16.to_le_bytes());
    s.write_all(&frame(b'Q', &query)).unwrap();
    // Read until Ready after the query; collect frames.
    let mut frames = Vec::new();
    let mut readies = 0;
    while readies < 2 {
        let mut head = [0u8; 5];
        s.read_exact(&mut head).unwrap();
        let mut body = vec![0u8; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
        s.read_exact(&mut body).unwrap();
        if head[0] == b'R' {
            readies += 1;
        }
        frames.push((head[0], body));
    }
    frames
}

/// What a routine says beside its result, and what an error concerns
/// (protocol version 18; PLAN.md §M30 A8 F4).
#[test]
fn notices_and_what_an_error_concerns() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.query(
        "CREATE TABLE t (id INTEGER PRIMARY KEY);
         CREATE FUNCTION f(n INTEGER) RETURNS SETOF INTEGER LANGUAGE plpgsql AS $$
         BEGIN
           RAISE NOTICE 'n is %', n USING DETAIL = 'more', HINT = 'less';
           RETURN QUERY SELECT * FROM generate_series(1, n);
         END $$",
        &[],
        Format::Typed,
    )
    .unwrap()
    .into_iter()
    .for_each(|r| assert!(r.is_ok(), "{r:?}"));
    assert!(c.take_notices().is_empty());
    let r = c.execute("SELECT * FROM f(3)", &[]).unwrap();
    assert_eq!(r.rows.len(), 3);
    let said = c.take_notices();
    let [n] = said.as_slice() else {
        panic!("{said:?}")
    };
    assert_eq!(
        (
            n.level.as_str(),
            n.says.code.as_str(),
            n.says.message.as_str()
        ),
        ("NOTICE", "00000", "n is 3")
    );
    assert_eq!(n.says.said.detail.as_deref(), Some("more"));
    assert_eq!(n.says.hint.as_deref(), Some("less"));
    assert!(c.take_notices().is_empty());
    c.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    let Err(Error::Server(e)) = c.execute(
        "DO $$ BEGIN RAISE WARNING 'now'; INSERT INTO t VALUES (1); END $$",
        &[],
    ) else {
        panic!("a duplicate went in")
    };
    assert_eq!(e.code, "23505");
    assert_eq!(e.said.table.as_deref(), Some("t"));
    assert_eq!(e.said.constraint.as_deref(), Some("t_pkey"));
    let context = e.said.context.unwrap();
    assert!(
        context.ends_with("PL/pgSQL function inline_code_block line 1 at SQL statement"),
        "{context}"
    );
    assert_eq!(c.take_notices()[0].level, "WARNING");
}

/// Errors carry a hint from protocol version 5 (PLAN.md §M14.10); an older
/// client's `E` is as it was: SQLSTATE and message only.
#[test]
fn hints_from_version_5() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute(
        "CREATE TABLE customers (id INT PRIMARY KEY, email TEXT)",
        &[],
    )
    .unwrap();
    let hint = |c: &mut Client, sql: &str| match c.execute(sql, &[]) {
        Err(Error::Server(e)) => (e.code, e.hint),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        hint(&mut c, "SELECT emial FROM customers"),
        (
            "42703".into(),
            Some("Perhaps you meant column \"email\".".into())
        )
    );
    assert_eq!(
        hint(&mut c, "SELECT * FROM custmers"),
        (
            "42P01".into(),
            Some("Perhaps you meant table \"customers\".".into())
        )
    );
    assert_eq!(
        hint(&mut c, "SELECT * FROM customers WHERE id = 'x'::text").1,
        Some("Compare values of one type: cast one side, as CAST(… AS integer) or …::text.".into())
    );
    // No hint is none, not an empty one.
    assert_eq!(hint(&mut c, "SELECT 'abc'::integer").1, None);
    c.close().unwrap();
    let frames = raw_frames(3, "SELECT 1/0");
    let e = &frames.iter().find(|f| f.0 == b'E').unwrap().1;
    let code_len = u32::from_le_bytes(e[0..4].try_into().unwrap()) as usize;
    let at = 4 + code_len;
    let message_len = u32::from_le_bytes(e[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(e.len(), at + 4 + message_len, "no hint before version 5");
}

/// A version-1 client (before registered types) gets them as text.
#[test]
fn version_1_clients_get_registered_types_as_text() {
    let (version, columns, row) =
        raw_query(1, "SELECT 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid");
    assert_eq!(version, 1);
    // u16 count, the string name, then the type tag: text.
    let name_len = u32::from_le_bytes(columns[2..6].try_into().unwrap()) as usize;
    assert_eq!(columns[6 + name_len], 4);
    assert_eq!(row[0], 4);
    assert_eq!(&row[5..], b"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
}

/// A version-2 client (before §M14.26's tags) gets a smallint as a bigint
/// and a time as text.
#[test]
fn version_2_clients_get_the_new_types_as_before() {
    let (version, columns, row) = raw_query(2, "SELECT 7::smallint AS a, time '10:00' AS b");
    assert_eq!(version, 2);
    // Two columns named "a" and "b" (u32 length 1 each), their tags.
    assert_eq!((columns[2 + 4 + 1], columns[2 + 4 + 1 + 1 + 4 + 1]), (2, 4));
    assert_eq!(row[0], 2);
    assert_eq!(i64::from_le_bytes(row[1..9].try_into().unwrap()), 7);
    assert_eq!(row[9], 4);
    assert_eq!(&row[14..], b"10:00:00");
}

/// Version 4 proves the password (SCRAM-SHA-256) and never sends it: a
/// password in Hello counts for nothing; the server's first answer is the
/// mechanism, and a client that does not go through with it is not let in.
#[test]
fn version_4_never_takes_a_password_in_hello() {
    use std::io::{Read, Write};
    let addr = start(None);
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let string = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    let mut hello = 4u16.to_le_bytes().to_vec();
    for part in ["nucleus", "", "nucleus", "test"] {
        string(&mut hello, part);
    }
    let mut frame = vec![b'H'];
    frame.extend_from_slice(&(hello.len() as u32).to_le_bytes());
    frame.extend_from_slice(&hello);
    s.write_all(&frame).unwrap();
    let mut head = [0u8; 5];
    s.read_exact(&mut head).unwrap();
    let mut body = vec![0u8; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
    s.read_exact(&mut body).unwrap();
    assert_eq!(head[0], b'A');
    assert_eq!(&body[4..], b"SCRAM-SHA-256");
    // Skipping the exchange (a query instead of client-first) fails.
    let mut query = Vec::new();
    string(&mut query, "SELECT 1");
    query.push(0);
    query.extend_from_slice(&0u16.to_le_bytes());
    let mut frame = vec![b'Q'];
    frame.extend_from_slice(&(query.len() as u32).to_le_bytes());
    frame.extend_from_slice(&query);
    s.write_all(&frame).unwrap();
    s.read_exact(&mut head).unwrap();
    assert_eq!(head[0], b'E');
}

/// Logins (PLAN.md §M14.25): an unclaimed database takes the server's
/// credentials; once it has an administrator with a password, its roles
/// decide.
#[test]
fn roles_decide_logins() {
    let addr = start(None);
    let as_user = |user: &str, password: &str| {
        Client::connect(Config {
            user: user.into(),
            password: Some(password.into()),
            ..config(addr)
        })
    };
    let code = |r: Result<Client, Error>| match r {
        Err(Error::Server(e)) => e.code,
        Err(e) => format!("{e}"),
        Ok(_) => "ok".into(),
    };
    // Unclaimed: the defaults (nucleus / nucleus) are the administrator.
    let mut admin0 = as_user("nucleus", "nucleus").unwrap();
    admin0
        .execute("CREATE USER app PASSWORD 'app-pw'", &[])
        .unwrap();
    // Still unclaimed (no administrator with a password): app's password
    // does not count yet, the defaults still do.
    assert_eq!(code(as_user("app", "app-pw")), "28P01");
    admin0
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-pw'", &[])
        .unwrap();
    // Claimed: the catalog decides.
    assert_eq!(code(as_user("nucleus", "nucleus")), "28P01");
    assert_eq!(code(as_user("root", "wrong")), "28P01");
    let mut root = as_user("root", "root-pw").unwrap();
    let mut app = as_user("app", "app-pw").unwrap();
    assert_eq!(
        app.rows("SELECT current_user, session_user", &[]).unwrap(),
        vec![vec![Value::from("app"), Value::from("app")]]
    );
    let err = app.execute("CREATE ROLE x", &[]).unwrap_err();
    assert!(matches!(err, Error::Server(e) if e.code == "42501"));
    // A role that may not log in, and an expired password.
    root.execute("ALTER ROLE app NOLOGIN", &[]).unwrap();
    assert_eq!(code(as_user("app", "app-pw")), "28P01");
    root.execute(
        "ALTER ROLE app LOGIN VALID UNTIL '2001-01-01 00:00:00+00'",
        &[],
    )
    .unwrap();
    assert_eq!(code(as_user("app", "app-pw")), "28P01");
    root.execute("ALTER ROLE app VALID UNTIL 'infinity'", &[])
        .unwrap();
    assert!(as_user("app", "app-pw").is_ok());
    // CONNECT on the database: PUBLIC's until revoked.
    root.execute("REVOKE CONNECT ON DATABASE nucleus FROM PUBLIC", &[])
        .unwrap();
    assert_eq!(code(as_user("app", "app-pw")), "42501");
    root.execute("GRANT CONNECT ON DATABASE nucleus TO app", &[])
        .unwrap();
    assert!(as_user("app", "app-pw").is_ok());
    // The last administrator who can log in stays one: without it the
    // defaults would be the administrator again.
    for sql in [
        "ALTER ROLE root NOSUPERUSER",
        "ALTER ROLE root NOLOGIN",
        "ALTER ROLE root PASSWORD NULL",
    ] {
        let err = root.execute(sql, &[]).unwrap_err();
        assert!(
            matches!(err, Error::Server(e) if e.code == "55000"),
            "{sql}"
        );
    }
    assert_eq!(code(as_user("nucleus", "nucleus")), "28P01");
    root.execute("CREATE USER boss SUPERUSER PASSWORD 'boss-pw'", &[])
        .unwrap();
    root.execute("ALTER ROLE boss NOSUPERUSER", &[]).unwrap();
    root.execute("DROP ROLE boss", &[]).unwrap();
    let err = root
        .execute("GRANT CONNECT ON DATABASE elsewhere TO app", &[])
        .unwrap_err();
    assert!(matches!(err, Error::Server(e) if e.code == "3D000"));
}

/// Tokens (PLAN.md §M14.25): a login name and a secret, proved by SCRAM as
/// any password; the session acts as the token's role under its ceiling.
#[test]
fn tokens_log_in_under_their_ceiling() {
    let addr = start(None);
    let login = |user: &str, password: &str| {
        Client::connect(Config {
            user: user.into(),
            password: Some(password.into()),
            ..config(addr)
        })
    };
    fn code<T>(r: Result<T, Error>) -> String {
        match r {
            Err(Error::Server(e)) => e.code,
            Err(e) => format!("{e}"),
            Ok(_) => "ok".into(),
        }
    }
    let mut admin = login("nucleus", "nucleus").unwrap();
    for sql in [
        "CREATE USER root SUPERUSER PASSWORD 'root-pw'",
        "CREATE TABLE notes (id int PRIMARY KEY, body text)",
        "CREATE TABLE secrets (x int)",
        "INSERT INTO notes VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO secrets VALUES (42)",
        "CREATE ROLE agent",
        "GRANT SELECT, INSERT ON notes TO agent",
        "GRANT SELECT ON secrets TO agent",
        "CREATE ROLE helper",
        "GRANT SELECT ON secrets TO helper",
        "GRANT INSERT ON notes TO helper",
        "GRANT helper TO agent",
    ] {
        admin.execute(sql, &[]).unwrap();
    }
    let token = |c: &mut Client, sql: &str| -> (String, String) {
        let r = c.rows(sql, &[]).unwrap();
        match (&r[0][1], &r[0][2]) {
            (Value::Text(l), Value::Text(s)) => (l.clone(), s.clone()),
            other => panic!("{other:?}"),
        }
    };
    let (rl, rs) = token(
        &mut admin,
        "CREATE TOKEN reader FOR agent READ ONLY ON TABLE notes",
    );
    let (wl, ws) = token(&mut admin, "CREATE TOKEN writer FOR agent");
    // A token acts as its role.
    let mut r = login(&rl, &rs).unwrap();
    assert_eq!(
        r.rows("SELECT current_user, count(*) FROM notes", &[])
            .unwrap(),
        vec![vec![Value::from("agent"), Value::Int(2)]]
    );
    // Its ceiling: read only, one table — through SET ROLE too.
    assert_eq!(
        code(r.execute("INSERT INTO notes VALUES (3, 'c')", &[])),
        "25006"
    );
    assert_eq!(code(r.execute("SELECT * FROM secrets", &[])), "42501");
    assert_eq!(code(r.execute("CREATE TABLE mine (x int)", &[])), "42501");
    r.execute("SET ROLE helper", &[]).unwrap();
    assert_eq!(code(r.execute("SELECT * FROM secrets", &[])), "42501");
    assert_eq!(
        code(r.execute("INSERT INTO notes VALUES (3, 'c')", &[])),
        "25006"
    );
    r.execute("RESET ROLE", &[]).unwrap();
    // No token can make tokens or set passwords.
    let mut w = login(&wl, &ws).unwrap();
    w.execute("INSERT INTO notes VALUES (3, 'c')", &[]).unwrap();
    assert_eq!(code(w.execute("SELECT x FROM secrets", &[])), "ok");
    assert_eq!(code(w.execute("CREATE TOKEN more", &[])), "42501");
    assert_eq!(
        code(w.execute("ALTER ROLE agent PASSWORD 'mine'", &[])),
        "42501"
    );
    // Wrong secrets, revoked and expired tokens do not log in.
    assert!(login(&rl, "wrong").is_err());
    assert!(login(&rl, &ws).is_err());
    assert!(login("nct_0000000000000000", &rs).is_err());
    admin.execute("DROP TOKEN reader", &[]).unwrap();
    assert!(login(&rl, &rs).is_err());
    let (el, es) = token(
        &mut admin,
        "CREATE TOKEN old FOR agent VALID UNTIL '2001-01-01 00:00:00+00'",
    );
    assert!(login(&el, &es).is_err());
    // Claiming the database does not touch tokens; dropping the role does.
    let mut root = login("root", "root-pw").unwrap();
    assert!(login(&wl, &ws).is_ok());
    root.execute("REVOKE ALL ON notes, secrets FROM agent, helper", &[])
        .unwrap();
    root.execute("DROP ROLE agent", &[]).unwrap();
    assert!(login(&wl, &ws).is_err());
}

/// A proxy for tests: each connection to it reaches `server` with a PROXY
/// protocol header naming `source` as the client (version 1 text, or
/// version 2 binary for an IPv4 source when `v2`).
fn proxy(server: SocketAddr, source: &str, v2: bool) -> SocketAddr {
    use std::io::{Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let source: std::net::IpAddr = source.parse().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut upstream = std::net::TcpStream::connect(server).unwrap();
            match (source, v2) {
                (std::net::IpAddr::V4(a), true) => {
                    let mut h = b"\r\n\r\n\0\r\nQUIT\n".to_vec();
                    h.extend([0x21, 0x11, 0, 12]);
                    h.extend(a.octets());
                    h.extend([127, 0, 0, 1, 0x30, 0x39, 0x4e, 0x23]);
                    upstream.write_all(&h).unwrap();
                }
                (a, _) => {
                    let family = if a.is_ipv4() { "TCP4" } else { "TCP6" };
                    let dst = if a.is_ipv4() { "127.0.0.1" } else { "::1" };
                    write!(upstream, "PROXY {family} {a} {dst} 12345 20035\r\n").unwrap();
                }
            }
            let (mut c2, mut u2) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut u2, &mut c2);
                let _ = c2.shutdown(std::net::Shutdown::Both);
            });
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match client.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if upstream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = upstream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    addr
}

/// Access rules over real sockets (PLAN.md §M14.25 "done when"): the same
/// user with full rights from one address and read only from another,
/// refused from a third; a role held only under its condition; a ceiling
/// of another role's rights; what the session sees of its connection.
#[test]
fn access_rules_decide_by_where_and_how() {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = listener.local_addr().unwrap();
    let server_config = nucleus_server::Config {
        trusted_proxies: vec!["127.0.0.1/32".into()],
        ..Default::default()
    };
    std::thread::spawn(move || serve(listener, db, server_config));
    let from = |source: &str| proxy(server, source, false);
    let login = |via: SocketAddr, user: &str, password: &str| {
        Client::connect(Config {
            user: user.into(),
            password: Some(password.into()),
            ..config(via)
        })
    };
    fn code<T>(r: Result<T, Error>) -> String {
        match r {
            Err(Error::Server(e)) => e.code,
            Err(e) => format!("{e}"),
            Ok(_) => "ok".into(),
        }
    }
    let admin_via = from("10.0.0.1");
    login(admin_via, "nucleus", "nucleus")
        .unwrap()
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-pw'", &[])
        .unwrap();
    let mut admin = login(admin_via, "root", "root-pw").unwrap();
    for sql in [
        "CREATE USER alice PASSWORD 'alice-pw'",
        "CREATE USER bob PASSWORD 'bob-pw'",
        "CREATE USER carol PASSWORD 'carol-pw'",
        "CREATE ROLE ops",
        "CREATE ROLE readers",
        "CREATE TABLE notes (id int)",
        "CREATE TABLE secret (x int)",
        "INSERT INTO secret VALUES (42)",
        "GRANT SELECT, INSERT ON notes TO alice, bob",
        "GRANT SELECT ON notes TO readers",
        "GRANT SELECT ON secret TO ops",
        "GRANT ops TO alice WHEN (source <<= '10.2.0.0/16' AND auth = 'password')",
        "CREATE ACCESS RULE admins FOR root FROM '10.0.0.0/8' ALLOW",
        "CREATE ACCESS RULE alice_desk FOR alice FROM '10.2.3.1/32' ALLOW",
        "CREATE ACCESS RULE alice_kiosk FOR alice FROM '10.2.3.2/32' ALLOW READ ONLY",
        "CREATE ACCESS RULE alice_home FOR alice FROM '192.168.0.0/16' ALLOW",
        "CREATE ACCESS RULE bob_lab FOR bob FROM '10.3.0.0/16' ALLOW AS ROLE readers",
        "CREATE ACCESS RULE no_carol FOR carol REJECT BEFORE admins",
    ] {
        admin.execute(sql, &[]).unwrap();
    }
    // A bad condition, method or address is refused when made.
    assert_eq!(
        code(admin.execute("GRANT ops TO bob WHEN (nope = 1)", &[])),
        "42703"
    );
    assert_eq!(
        code(admin.execute("GRANT ops TO bob WHEN (auth)", &[])),
        "42804"
    );
    assert_eq!(
        code(admin.execute("CREATE ACCESS RULE x AUTH magic ALLOW", &[])),
        "22023"
    );
    assert_eq!(
        code(admin.execute("CREATE ACCESS RULE x FROM 'nope' ALLOW", &[])),
        "22P02"
    );
    // From the desk: everything alice has, and ops (its condition holds).
    let mut desk = login(from("10.2.3.1"), "alice", "alice-pw").unwrap();
    desk.execute("INSERT INTO notes VALUES (1)", &[]).unwrap();
    assert_eq!(
        desk.rows(
            "SELECT x, current_setting('nucleus.client_addr'), current_setting('nucleus.access_rule') FROM secret",
            &[]
        )
        .unwrap(),
        vec![vec![Value::Integer(42), Value::from("10.2.3.1"), Value::from("alice_desk")]]
    );
    assert_eq!(
        code(desk.execute("SET nucleus.client_addr = '1.2.3.4'", &[])),
        "55P02"
    );
    // From the kiosk: read only.
    let mut kiosk = login(from("10.2.3.2"), "alice", "alice-pw").unwrap();
    assert_eq!(code(kiosk.execute("SELECT count(*) FROM notes", &[])), "ok");
    assert_eq!(
        code(kiosk.execute("INSERT INTO notes VALUES (2)", &[])),
        "25006"
    );
    // From home: alice, but not ops (its condition does not hold).
    let mut home = login(from("192.168.7.7"), "alice", "alice-pw").unwrap();
    home.execute("INSERT INTO notes VALUES (3)", &[]).unwrap();
    assert_eq!(code(home.execute("SELECT x FROM secret", &[])), "42501");
    assert_eq!(code(home.execute("SET ROLE ops", &[])), "42501");
    // From anywhere else: no rule admits her; carol never.
    assert_eq!(
        code(login(from("172.16.0.1"), "alice", "alice-pw")),
        "28000"
    );
    assert_eq!(code(login(from("10.0.0.5"), "carol", "carol-pw")), "28000");
    // From the lab, bob has only what readers have as well.
    let mut lab = login(proxy(server, "10.3.0.9", true), "bob", "bob-pw").unwrap();
    assert_eq!(code(lab.execute("SELECT count(*) FROM notes", &[])), "ok");
    assert_eq!(
        code(lab.execute("INSERT INTO notes VALUES (4)", &[])),
        "42501"
    );
    // nc_catalog.sessions: who, from where, by which rule, under what.
    let rows = admin
        .rows(
            "SELECT user_name, client_addr, access_rule, read_only, as_role, front_end, auth_method
             FROM nc_catalog.sessions WHERE session_user_name IN ('alice', 'bob') ORDER BY client_addr",
            &[],
        )
        .unwrap();
    assert_eq!(
        rows,
        vec![
            vec![
                Value::from("alice"),
                Value::from("10.2.3.1"),
                Value::from("alice_desk"),
                Value::Bool(false),
                Value::Null,
                Value::from("ncp"),
                Value::from("password"),
            ],
            vec![
                Value::from("alice"),
                Value::from("10.2.3.2"),
                Value::from("alice_kiosk"),
                Value::Bool(true),
                Value::Null,
                Value::from("ncp"),
                Value::from("password"),
            ],
            vec![
                Value::from("bob"),
                Value::from("10.3.0.9"),
                Value::from("bob_lab"),
                Value::Bool(false),
                Value::from("readers"),
                Value::from("ncp"),
                Value::from("password"),
            ],
            vec![
                Value::from("alice"),
                Value::from("192.168.7.7"),
                Value::from("alice_home"),
                Value::Bool(false),
                Value::Null,
                Value::from("ncp"),
                Value::from("password"),
            ],
        ]
    );
    // alice sees her own sessions only.
    assert_eq!(
        desk.rows(
            "SELECT count(*) FROM nc_catalog.sessions WHERE session_user_name <> 'alice'",
            &[]
        )
        .unwrap(),
        vec![vec![Value::Int(0)]]
    );
    // Without rules, every login is admitted again.
    for r in [
        "no_carol",
        "admins",
        "alice_desk",
        "alice_kiosk",
        "alice_home",
        "bob_lab",
    ] {
        admin
            .execute(&format!("DROP ACCESS RULE {r}"), &[])
            .unwrap();
    }
    assert!(login(from("172.16.0.1"), "carol", "carol-pw").is_ok());
}

/// Two real source addresses, without a proxy: 127.0.0.1 and ::1 (where
/// the host has IPv6).
#[test]
fn access_rules_see_the_real_address() {
    let Ok(v6) = TcpListener::bind("[::1]:0") else {
        return; // no IPv6 here
    };
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
    let (a4, a6) = (v4.local_addr().unwrap(), v6.local_addr().unwrap());
    let db2 = Arc::clone(&db);
    std::thread::spawn(move || serve(v4, db, nucleus_server::Config::default()));
    std::thread::spawn(move || serve(v6, db2, nucleus_server::Config::default()));
    Client::connect(config(a4))
        .unwrap()
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-pw'", &[])
        .unwrap();
    let mut admin = Client::connect(Config {
        user: "root".into(),
        password: Some("root-pw".into()),
        ..config(a4)
    })
    .unwrap();
    for sql in [
        "CREATE USER dave PASSWORD 'dave-pw'",
        "CREATE TABLE t (x int)",
        "GRANT SELECT, INSERT ON t TO dave",
        "CREATE ACCESS RULE everyone_v4 FROM '127.0.0.1/32' ALLOW",
        "CREATE ACCESS RULE dave_v6 FOR dave FROM '::1/128' ALLOW READ ONLY",
    ] {
        admin.execute(sql, &[]).unwrap();
    }
    let dave = |at: SocketAddr| {
        Client::connect(Config {
            user: "dave".into(),
            password: Some("dave-pw".into()),
            ..config(at)
        })
        .unwrap()
    };
    assert!(dave(a4).execute("INSERT INTO t VALUES (1)", &[]).is_ok());
    let err = dave(a6)
        .execute("INSERT INTO t VALUES (2)", &[])
        .unwrap_err();
    assert!(matches!(err, Error::Server(e) if e.code == "25006"));
    // root from ::1: no rule admits it.
    assert!(
        Client::connect(Config {
            user: "root".into(),
            password: Some("root-pw".into()),
            ..config(a6)
        })
        .is_err()
    );
}

/// A server on a real database (the real clock: for timeouts and lock
/// times), with `config`.
fn start_real(config: nucleus_server::Config) -> SocketAddr {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = nucleus_platform::temp_dir().join(format!(
        "nucleus-client-test-{}-{}",
        nucleus_platform::process_id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db: Arc<dyn Kv> = Arc::new(Database::open(&dir, Options::default()).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || serve(listener, db, config));
    addr
}

/// Protection (PLAN.md §M14.25): failed logins slowed and then locked,
/// connection limits, statement budgets — a timeout, and a token's rows,
/// scan and rate.
#[test]
fn protection_limits_logins_and_statements() {
    let addr = start_real(nucleus_server::Config {
        max_connections: Some(6),
        ..Default::default()
    });
    let login = |user: &str, password: &str| {
        Client::connect(Config {
            user: user.into(),
            password: Some(password.into()),
            ..config(addr)
        })
    };
    fn code<T>(r: Result<T, Error>) -> String {
        match r {
            Err(Error::Server(e)) => e.code,
            Err(e) => format!("{e}"),
            Ok(_) => "ok".into(),
        }
    }
    login("nucleus", "nucleus")
        .unwrap()
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-password'", &[])
        .unwrap();
    let mut root = login("root", "root-password").unwrap();
    for sql in [
        "ALTER DATABASE nucleus SET login_lock_failures = 3",
        "ALTER DATABASE nucleus SET login_lock_time = '1 minute'",
        "CREATE USER app PASSWORD 'app-password' CONNECTION LIMIT 2",
        "CREATE USER other PASSWORD 'other-password'",
        "CREATE ROLE agent",
        "CREATE TABLE t (x int)",
        "INSERT INTO t SELECT * FROM generate_series(1, 100)",
        "GRANT SELECT ON t TO agent, app",
    ] {
        root.execute(sql, &[]).unwrap();
    }
    // Three failures lock app: then even its password is refused; another
    // role is not touched.
    for _ in 0..3 {
        assert_eq!(code(login("app", "wrong")), "28P01");
    }
    assert_eq!(code(login("app", "app-password")), "28000");
    assert!(login("other", "other-password").is_ok());
    // The lock is in memory for a lock time; another server would not have
    // it — here the setting shortens it to nothing for the rest.
    root.execute("ALTER DATABASE nucleus SET login_lock_time = '1ms'", &[])
        .unwrap();
    // (The lock already set lasts its minute; a fresh role shows the count
    // starting again after a success.)
    root.execute(
        "CREATE USER app2 PASSWORD 'app2-password' CONNECTION LIMIT 2",
        &[],
    )
    .unwrap();
    root.execute("GRANT SELECT ON t TO app2", &[]).unwrap();
    assert_eq!(code(login("app2", "wrong")), "28P01");
    assert!(login("app2", "app2-password").is_ok());
    // CONNECTION LIMIT 2: a third session at once is refused.
    let a = login("app2", "app2-password").unwrap();
    let b = login("app2", "app2-password").unwrap();
    assert_eq!(code(login("app2", "app2-password")), "53300");
    drop(a);
    drop(b);
    // The server sees the sessions end a moment later.
    let mut ok = false;
    for _ in 0..50 {
        if login("app2", "app2-password").is_ok() {
            ok = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(ok);
    // statement_timeout: the session's, or the database's.
    root.execute("SET statement_timeout = '50ms'", &[]).unwrap();
    assert_eq!(
        code(root.execute("SELECT count(*) FROM generate_series(1, 50000000)", &[])),
        "57014"
    );
    assert_eq!(
        code(root.execute(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT count(*) FROM r",
            &[]
        )),
        "57014"
    );
    root.execute("RESET statement_timeout", &[]).unwrap();
    assert_eq!(code(root.execute("SELECT count(*) FROM t", &[])), "ok");
    // A token's budgets.
    let r = root
        .rows(
            "CREATE TOKEN bot FOR agent ROWS 5 SCAN 50 RATE 4 PER MINUTE TIMEOUT '1 minute'",
            &[],
        )
        .unwrap();
    let (Value::Text(l), Value::Text(s)) = (&r[0][1], &r[0][2]) else {
        panic!("{r:?}")
    };
    let mut bot = login(l, s).unwrap();
    assert_eq!(
        code(bot.execute("SELECT x FROM t WHERE x <= 5", &[])),
        "54000"
    ); // reads 100
    assert_eq!(code(bot.execute("SELECT x FROM t LIMIT 6", &[])), "54000"); // returns 6
    assert_eq!(code(bot.execute("SELECT 1", &[])), "ok");
    assert_eq!(code(bot.execute("SELECT 2", &[])), "ok");
    assert_eq!(code(bot.execute("SELECT 3", &[])), "53400"); // the fifth a minute
    assert_eq!(
        root.rows(
            "SELECT max_rows, max_scan, rate_per_minute FROM nc_catalog.tokens WHERE name = 'bot'",
            &[]
        )
        .unwrap(),
        vec![vec![Value::Int(5), Value::Int(50), Value::Int(4)]]
    );
}

/// The audit log (PLAN.md §M14.25 "done when"): every login and every
/// change of access recorded, statements as asked, and a broken chain —
/// an edit, a gap, a cut end — detected.
#[test]
fn the_audit_log_records_and_shows_tampering() {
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
    let kv = Arc::clone(&db);
    std::thread::spawn(move || serve(listener, kv, nucleus_server::Config::default()));
    let login = |user: &str, password: &str| {
        Client::connect(Config {
            user: user.into(),
            password: Some(password.into()),
            ..config(addr)
        })
    };
    login("nucleus", "nucleus")
        .unwrap()
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-pw'", &[])
        .unwrap();
    let mut root = login("root", "root-pw").unwrap();
    for sql in [
        "CREATE USER app PASSWORD 'app-pw'",
        "CREATE TABLE pay (x int)",
        "GRANT SELECT, INSERT ON pay TO app",
        "ALTER DATABASE nucleus SET audit_tables = 'pay'",
    ] {
        root.execute(sql, &[]).unwrap();
    }
    assert!(login("app", "wrong").is_err());
    let mut app = login("app", "app-pw").unwrap();
    app.execute("INSERT INTO pay VALUES (1)", &[]).unwrap();
    app.execute("SELECT * FROM pay", &[]).unwrap();
    assert!(app.execute("DROP TABLE pay", &[]).is_err()); // refused: recorded too
    let rows = root
        .rows(
            "SELECT kind, ok, coalesce(code, ''), session_user_name, client_addr, detail FROM nc_catalog.audit ORDER BY seq",
            &[],
        )
        .unwrap();
    let text = |v: &Value| match v {
        Value::Text(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    };
    let lines: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(text).collect::<Vec<_>>().join(" | "))
        .collect();
    let want = [
        "login | true |  | nucleus | 127.0.0.1 | admitted",
        "ddl | true |  | nucleus | 127.0.0.1 | CREATE USER root SUPERUSER PASSWORD '***'",
        "login | true |  | root | 127.0.0.1 | admitted",
        "ddl | true |  | root | 127.0.0.1 | CREATE USER app PASSWORD '***'",
        "ddl | true |  | root | 127.0.0.1 | CREATE TABLE pay (x int)",
        "ddl | true |  | root | 127.0.0.1 | GRANT SELECT, INSERT ON pay TO app",
        "ddl | true |  | root | 127.0.0.1 | ALTER DATABASE nucleus SET audit_tables = 'pay'",
        "login | false | 28P01 | app | 127.0.0.1 | password authentication failed for user \"app\"",
        "login | true |  | app | 127.0.0.1 | admitted",
        "statement | true |  | app | 127.0.0.1 | INSERT INTO pay VALUES (1)",
        "statement | true |  | app | 127.0.0.1 | SELECT * FROM pay",
        "ddl | false | 42501 | app | 127.0.0.1 | DROP TABLE pay",
    ];
    assert_eq!(lines, want);
    let chain = |root: &mut Client| {
        root.rows(
            "SELECT records, intact, broken_at, problem FROM nc_catalog.audit_chain",
            &[],
        )
        .unwrap()
    };
    // (The query itself is not recorded: it touches no audited table.)
    assert_eq!(
        chain(&mut root),
        vec![vec![
            Value::Int(12),
            Value::Bool(true),
            Value::Null,
            Value::Null
        ]]
    );
    // Only an administrator reads it.
    assert_eq!(
        app.rows("SELECT count(*) FROM nc_catalog.audit", &[])
            .unwrap(),
        vec![vec![Value::Int(0)]]
    );
    // Tampering, straight in the store: an edit, a gap, a cut end.
    let key = |seq: u64| {
        let mut k = vec![0x00, 0x12];
        k.extend_from_slice(&seq.to_be_bytes());
        k
    };
    let mut txn = db.begin(nucleus_kv::TxnOptions::default()).unwrap();
    let mut rec = txn.get(&key(4)).unwrap().unwrap();
    let at = rec.windows(8).position(|w| w == b"USER app").unwrap();
    rec[at] = b'X';
    txn.put(&key(4), &rec).unwrap();
    txn.commit().unwrap();
    let broken = chain(&mut root);
    assert_eq!(
        broken[0][1..],
        [
            Value::Bool(false),
            Value::Int(4),
            Value::from("it was changed")
        ]
    );
    // Put back exactly, it holds again; a record taken out is a gap.
    let mut txn = db.begin(nucleus_kv::TxnOptions::default()).unwrap();
    rec[at] = b'U';
    txn.put(&key(4), &rec).unwrap();
    let six = txn.get(&key(6)).unwrap().unwrap();
    txn.delete(&key(6)).unwrap();
    txn.commit().unwrap();
    let broken = chain(&mut root);
    assert_eq!(
        broken[0][1..],
        [
            Value::Bool(false),
            Value::Int(6),
            Value::from("a record is missing")
        ]
    );
    // The last records cut off: the head still names them.
    let mut txn = db.begin(nucleus_kv::TxnOptions::default()).unwrap();
    txn.put(&key(6), &six).unwrap();
    txn.delete(&key(12)).unwrap();
    txn.commit().unwrap();
    let broken = chain(&mut root);
    assert_eq!(
        broken[0][1..],
        [
            Value::Bool(false),
            Value::Int(12),
            Value::from("the last records are missing (the head names more)")
        ]
    );
}

/// Results stream (PLAN.md §M14.11): a cursor reads a statement's rows a
/// batch at a time, the server waiting for each; dropped early, it stops
/// the statement; an error after rows ends it as its last item.
#[test]
fn cursors_fetch_in_batches() {
    let mut c = Client::connect(config(start(None))).unwrap();
    let mut cur = c
        .cursor(
            "SELECT i, 'r' || i FROM generate_series(1, 10000) i",
            &[],
            128,
        )
        .unwrap();
    assert_eq!(cur.columns()[1].ty, Type::Text);
    let mut n = 0i64;
    for row in &mut cur {
        let row = row.unwrap();
        n += 1;
        assert_eq!(row[0], Value::Integer(n as i32));
    }
    assert_eq!(n, 10_000);
    assert_eq!(cur.command(), Some(("SELECT", 10_000)));
    drop(cur);

    // Ten billion rows: only what is read is ever produced.
    let big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
    let mut cur = c.cursor(big, &[], 1000).unwrap();
    let first: Vec<_> = (&mut cur).take(2500).map(Result::unwrap).collect();
    assert_eq!(first.len(), 2500);
    // Closed in the middle of a batch: what was sent is counted.
    assert_eq!(cur.close().unwrap(), ("SELECT".into(), 3000));
    // (0: the default batch.)
    let mut cur = c.cursor(big, &[], 0).unwrap();
    assert!(cur.next().unwrap().is_ok());
    drop(cur);
    assert_eq!(c.status(), TxnStatus::Idle);
    assert_eq!(
        c.rows("SELECT 1", &[]).unwrap(),
        vec![vec![Value::Integer(1)]]
    );

    // An error before the first row; after rows, as the last item.
    match c.cursor("SELECT nope", &[], 10) {
        Err(Error::Server(e)) => assert_eq!(e.code, "42703"),
        other => panic!("{other:?}"),
    }
    let rows: Vec<_> = c
        .cursor(
            "SELECT 1 / (500 - i) FROM generate_series(1, 1000) i",
            &[],
            100,
        )
        .unwrap()
        .collect();
    assert_eq!(rows.len(), 500);
    assert!(rows[..499].iter().all(Result::is_ok));
    match &rows[499] {
        Err(Error::Server(e)) => assert_eq!(e.code, "22012"),
        other => panic!("{other:?}"),
    }

    // In a block the statement's snapshot stays the block's; a cursor of a
    // statement without rows has none; batches need one statement.
    c.execute("BEGIN", &[]).unwrap();
    let cur = c.cursor("CREATE TABLE cu (id INT)", &[], 10).unwrap();
    assert!(cur.columns().is_empty());
    assert_eq!(cur.command(), Some(("CREATE TABLE", 0)));
    drop(cur);
    c.execute("INSERT INTO cu SELECT * FROM generate_series(1, 50)", &[])
        .unwrap();
    let n = c.cursor("SELECT id FROM cu", &[], 7).unwrap().count();
    assert_eq!(n, 50);
    c.execute("COMMIT", &[]).unwrap();
    match c.cursor("SELECT 1; SELECT 2", &[], 10) {
        Err(Error::Server(e)) => assert_eq!(e.code, "42601"),
        other => panic!("{other:?}"),
    }
}

/// Time a cursor's client spends between batches is not the statement's:
/// a statement timeout counts the server's work only.
#[test]
fn a_cursors_pauses_are_not_statement_time() {
    let mut c = Client::connect(config(start_real(nucleus_server::Config::default()))).unwrap();
    c.execute("SET statement_timeout = '300ms'", &[]).unwrap();
    let cur = c
        .cursor("SELECT i FROM generate_series(1, 40) i", &[], 10)
        .unwrap();
    let mut n = 0;
    for row in cur {
        row.unwrap();
        n += 1;
        if n % 10 == 0 {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    assert_eq!(n, 40);
}

/// Columnar results (PLAN.md §M14.11 L3): every type, NULLs, batches the
/// size asked for — each cell the value a cursor gives.
#[test]
fn columnar_batches_match_rows() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute(
        "CREATE TABLE col (id INT PRIMARY KEY, b BOOLEAN, s SMALLINT, big BIGINT, r REAL, f FLOAT, \
         n NUMERIC(10, 2), t TEXT, ch CHAR(3), bt BYTEA, d DATE, tm TIME, ts TIMESTAMP, tz TIMESTAMPTZ, \
         iv INTERVAL, u UUID, ip INET, net CIDR, arr INT[])",
        &[],
    )
    .unwrap();
    c.execute(
        "INSERT INTO col SELECT i, i % 2 = 0, i::smallint, i * 1000000000000, i / 4.0, i / 8.0, i / 3.0, \
         'v' || i, 'c' || (i % 10), decode('ff00', 'hex'), DATE '2024-01-01' + i, TIME '12:00' + i * INTERVAL '1 second', \
         TIMESTAMP '2024-01-01' + i * INTERVAL '1 hour', TIMESTAMPTZ '2024-01-01 00:00Z' + i * INTERVAL '1 minute', \
         i * INTERVAL '1 day', gen_random_uuid(), '10.0.0.1'::inet, '10.0.0.0/8'::cidr, ARRAY[i, NULL] \
         FROM generate_series(1, 2500) i",
        &[],
    )
    .unwrap();
    // Every third row NULL in every column but the key.
    c.execute(
        "UPDATE col SET b = NULL, s = NULL, big = NULL, r = NULL, f = NULL, n = NULL, t = NULL, ch = NULL, \
         bt = NULL, d = NULL, tm = NULL, ts = NULL, tz = NULL, iv = NULL, u = NULL, ip = NULL, net = NULL, \
         arr = NULL WHERE id % 3 = 0",
        &[],
    )
    .unwrap();
    let sql = "SELECT * FROM col ORDER BY id";
    let rows: Vec<Vec<Value>> = c.rows(sql, &[]).unwrap();
    let mut batches = c.batches(sql, &[], 1000).unwrap();
    assert_eq!(batches.columns()[16].ty, Type::Inet);
    let mut seen = 0;
    let mut sizes = Vec::new();
    for batch in &mut batches {
        let batch = batch.unwrap();
        sizes.push(batch.rows());
        for i in 0..batch.rows() {
            for (col, want) in rows[seen + i].iter().enumerate() {
                assert_eq!(
                    &batch.value(i, col).unwrap(),
                    want,
                    "row {} column {col}",
                    seen + i
                );
            }
        }
        seen += batch.rows();
    }
    assert_eq!(sizes, [1000, 1000, 500]);
    assert_eq!(batches.command(), Some(("SELECT", 2500)));
    drop(batches);

    // Typed buffers: no value per cell.
    let mut b = c
        .batches("SELECT id, big FROM col WHERE id <= 10 ORDER BY id", &[], 0)
        .unwrap();
    let batch = b.next().unwrap().unwrap();
    assert_eq!(
        batch.column(0).i32s().unwrap(),
        &(1..=10).collect::<Vec<_>>()[..]
    );
    assert!(batch.column(1).is_null(2) && !batch.column(1).is_null(3));
    assert_eq!(batch.column(1).i64s().unwrap()[3], 4_000_000_000_000);
    assert!(b.next().is_none());
    drop(b);

    // Closed early; an empty result has no batch; an error after batches
    // is the last item.
    let big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
    let mut b = c.batches(big, &[], 4096).unwrap();
    assert_eq!(b.next().unwrap().unwrap().rows(), 4096);
    // (The server waits after each batch: one was sent.)
    assert_eq!(b.close().unwrap(), ("SELECT".into(), 4096));
    assert!(
        c.batches("SELECT * FROM col WHERE false", &[], 0)
            .unwrap()
            .next()
            .is_none()
    );
    let items: Vec<_> = c
        .batches(
            "SELECT 1 / (250 - i) FROM generate_series(1, 400) i",
            &[],
            100,
        )
        .unwrap()
        .collect();
    assert_eq!(items.len(), 4);
    assert_eq!(
        items[..2]
            .iter()
            .map(|b| b.as_ref().unwrap().rows())
            .sum::<usize>(),
        200
    );
    assert_eq!(items[2].as_ref().unwrap().rows(), 49);
    assert!(matches!(&items[3], Err(Error::Server(e)) if e.code == "22012"));
    assert_eq!(c.status(), TxnStatus::Idle);
}

/// Columnar results end to end (PLAN.md §M14.20 V10): a scan's batches go
/// out as they are — of row and column tables, filtered (in parallel),
/// any fetch size, an error part way — and give each cell a cursor gives.
#[test]
fn columnar_results_from_batches_match_rows() {
    let mut c = Client::connect(config(start(None))).unwrap();
    for (t, with) in [("vr", ""), ("vc", " WITH (storage = column)")] {
        c.execute(
            &format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY, s SMALLINT, big BIGINT, f FLOAT, b BOOLEAN, \
                 t TEXT, d DATE, ts TIMESTAMP, n NUMERIC(8, 2)){with}"
            ),
            &[],
        )
        .unwrap();
        c.execute(
            &format!(
                "INSERT INTO {t} SELECT i, (i % 300)::smallint, i::bigint * 1000000007, i / 7.0, i % 3 = 0, \
                 CASE WHEN i % 5 = 0 THEN NULL ELSE 'v' || i END, DATE '2024-01-01' + i % 400, \
                 TIMESTAMP '2024-01-01' + i * INTERVAL '1 minute', i / 3.0 \
                 FROM generate_series(1, 30000) i"
            ),
            &[],
        )
        .unwrap();
        c.execute(
            &format!("UPDATE {t} SET big = NULL, f = NULL, d = NULL WHERE id % 11 = 0"),
            &[],
        )
        .unwrap();
    }
    for t in ["vr", "vc"] {
        for sql in [
            format!("SELECT * FROM {t}"),
            format!("SELECT id, t, big FROM {t} WHERE id % 7 <> 0 AND f < 3000"),
            format!("SELECT id * 2, t || '!', f + 1, b FROM {t} WHERE b OR d IS NULL"),
        ] {
            let rows: Vec<Vec<Value>> = c.rows(&sql, &[]).unwrap();
            for fetch in [0, 1000, 333] {
                let mut seen = 0;
                let mut batches = c.batches(&sql, &[], fetch).unwrap();
                for batch in &mut batches {
                    let batch = batch.unwrap();
                    if fetch > 0 {
                        assert!(batch.rows() <= fetch as usize, "{sql}");
                    }
                    for i in 0..batch.rows() {
                        for (col, want) in rows[seen + i].iter().enumerate() {
                            assert_eq!(
                                &batch.value(i, col).unwrap(),
                                want,
                                "{sql} (fetch {fetch}): row {} column {col}",
                                seen + i
                            );
                        }
                    }
                    seen += batch.rows();
                }
                assert_eq!(seen, rows.len(), "{sql} (fetch {fetch})");
                assert_eq!(batches.command(), Some(("SELECT", rows.len() as u64)));
            }
        }
        // An error part way: the rows before it, then the error.
        let items: Vec<_> = c
            .batches(&format!("SELECT 1 / (250 - id) FROM {t}"), &[], 100)
            .unwrap()
            .collect();
        assert_eq!(items.len(), 4, "{t}");
        assert_eq!(
            items[..3]
                .iter()
                .map(|b| b.as_ref().unwrap().rows())
                .collect::<Vec<_>>(),
            [100, 100, 49]
        );
        assert!(matches!(&items[3], Err(Error::Server(e)) if e.code == "22012"));
        // Closed early.
        let mut b = c.batches(&format!("SELECT * FROM {t}"), &[], 4096).unwrap();
        assert_eq!(b.next().unwrap().unwrap().rows(), 4096);
        assert_eq!(b.close().unwrap(), ("SELECT".into(), 4096));
    }
    assert_eq!(c.status(), TxnStatus::Idle);
}

/// Bulk load (PLAN.md §M14.11 L5): `COPY … FROM STDIN` in text and CSV,
/// and typed rows as columnar batches — each row checked as an INSERT's;
/// a failure stores nothing.
#[test]
fn copy_loads_text_csv_and_rows() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute(
        "CREATE TABLE ld (id INT PRIMARY KEY, name TEXT NOT NULL DEFAULT 'none', score FLOAT, born DATE)",
        &[],
    )
    .unwrap();
    let text = b"1\tann\t1.5\t2000-01-02\n2\tb\\tob\t\\N\t\\N\n";
    assert_eq!(c.copy_in("COPY ld FROM STDIN", &mut &text[..]).unwrap(), 2);
    let csv = b"id,score\n3,2.5\n4,\n";
    assert_eq!(
        c.copy_in(
            "COPY ld (id, score) FROM STDIN WITH (FORMAT csv, HEADER)",
            &mut &csv[..]
        )
        .unwrap(),
        2
    );
    assert_eq!(
        c.rows("SELECT id, name, score, born FROM ld ORDER BY id", &[])
            .unwrap(),
        vec![
            vec![
                Value::Integer(1),
                Value::from("ann"),
                Value::Float(1.5),
                Value::Date(1)
            ],
            vec![
                Value::Integer(2),
                Value::from("b\tob"),
                Value::Null,
                Value::Null
            ],
            vec![
                Value::Integer(3),
                Value::from("none"),
                Value::Float(2.5),
                Value::Null
            ],
            vec![
                Value::Integer(4),
                Value::from("none"),
                Value::Null,
                Value::Null
            ],
        ]
    );

    // A bad row (here a duplicate key on the third line) stores nothing,
    // and says where it was.
    let bad = b"10\tx\t\\N\t\\N\n11\ty\t\\N\t\\N\n1\tdup\t\\N\t\\N\n";
    match c.copy_in("COPY ld FROM STDIN", &mut &bad[..]) {
        Err(Error::Server(e)) => {
            assert_eq!(e.code, "23505");
            assert!(e.message.contains("line 3"), "{}", e.message);
        }
        other => panic!("{other:?}"),
    }
    let bad = b"20\tx\textra\t\\N\tmore\n";
    match c.copy_in("COPY ld FROM STDIN", &mut &bad[..]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "22P04"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        c.rows("SELECT count(*) FROM ld", &[]).unwrap(),
        vec![vec![Value::Int(4)]]
    );

    // Typed rows, as columnar batches, in one call.
    let n = c
        .copy_rows(
            "COPY ld (id, name, score) FROM STDIN",
            (100..70_100).map(|i| {
                vec![
                    Value::Int(i),
                    Value::Text(format!("n{i}")),
                    if i % 7 == 0 {
                        Value::Null
                    } else {
                        Value::Integer(i as i32)
                    },
                ]
            }),
        )
        .unwrap();
    assert_eq!(n, 70_000);
    assert_eq!(
        c.rows(
            "SELECT count(*), sum(score)::bigint, max(name) FROM ld WHERE id >= 100",
            &[]
        )
        .unwrap(),
        vec![vec![
            Value::Int(70_000),
            Value::Int((100..70_100i64).filter(|i| i % 7 != 0).sum()),
            Value::from("n9999")
        ]]
    );
    match c.copy_rows("COPY ld (id) FROM STDIN", [vec![Value::from("x")]]) {
        Err(Error::Value(m)) => assert!(m.contains("\"id\""), "{m}"),
        other => panic!("{other:?}"),
    }
    // A COPY through a call without data is refused, and the connection
    // goes on.
    match c.execute("COPY ld FROM STDIN", &[]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "57014"),
        other => panic!("{other:?}"),
    }
    match c.copy_in("COPY nope FROM STDIN", &mut &b""[..]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "42P01"),
        other => panic!("{other:?}"),
    }
    assert_eq!(c.status(), TxnStatus::Idle);
    assert_eq!(
        c.rows("SELECT 1", &[]).unwrap(),
        vec![vec![Value::Integer(1)]]
    );
}

/// Statements sent pipelined: each one's result in order, a failure in
/// its place and the rest run, a transaction's failure kept by the
/// statements after it, over many windows.
#[test]
fn pipelined_statements_answer_in_order() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE TABLE pl (k INT PRIMARY KEY, v TEXT)", &[])
        .unwrap();
    let rows: Vec<[Value; 2]> = (0..3000)
        .map(|i| [Value::Int(i), Value::from(format!("v{i}").as_str())])
        .collect();
    let inserts: Vec<(&str, &[Value])> = rows
        .iter()
        .map(|r| ("INSERT INTO pl VALUES ($1, $2)", &r[..]))
        .collect();
    let r = c.pipeline(&inserts).unwrap();
    assert_eq!(r.len(), 3000);
    assert!(r.iter().all(|r| r.as_ref().unwrap().count == 1));

    let keys: Vec<[Value; 1]> = (0..3000).rev().map(|i| [Value::Int(i)]).collect();
    let mut reads: Vec<(&str, &[Value])> = keys
        .iter()
        .map(|k| ("SELECT v FROM pl WHERE k = $1", &k[..]))
        .collect();
    reads.insert(10, ("SELECT * FROM nosuch", &[]));
    reads.insert(20, ("", &[]));
    reads.insert(30, ("SELECT 1; SELECT 2", &[]));
    let r = c.pipeline(&reads).unwrap();
    assert_eq!(r.len(), 3003);
    assert_eq!(r[10].as_ref().unwrap_err().code, "42P01");
    let empty = r[20].as_ref().unwrap();
    assert_eq!((empty.command.as_str(), empty.has_rows), ("", false));
    assert_eq!(r[30].as_ref().unwrap().rows, vec![vec![Value::Integer(2)]]);
    let values: Vec<Value> = r
        .iter()
        .enumerate()
        .filter(|(i, _)| ![10, 20, 30].contains(i))
        .map(|(_, r)| r.as_ref().unwrap().rows[0][0].clone())
        .collect();
    let expected: Vec<Value> = (0..3000)
        .rev()
        .map(|i| Value::from(format!("v{i}").as_str()))
        .collect();
    assert_eq!(values, expected);

    let r = c
        .pipeline(&[
            ("BEGIN", &[]),
            ("INSERT INTO pl VALUES (5000, 'x')", &[]),
            ("SELECT 1/0", &[]),
            ("INSERT INTO pl VALUES (5001, 'y')", &[]),
            ("ROLLBACK", &[]),
            ("SELECT count(*) FROM pl", &[]),
        ])
        .unwrap();
    assert_eq!(r[2].as_ref().unwrap_err().code, "22012");
    assert_eq!(r[3].as_ref().unwrap_err().code, "25P02");
    assert_eq!(r[5].as_ref().unwrap().rows, vec![vec![Value::Int(3000)]]);
    assert_eq!(c.status(), TxnStatus::Idle);
    // The connection goes on as before.
    assert_eq!(
        c.rows("SELECT 7", &[]).unwrap(),
        vec![vec![Value::Integer(7)]]
    );
}

/// Many statements with large replies: sent in windows, neither side
/// waits for the other's writes for ever.
#[test]
fn pipelined_large_replies_do_not_deadlock() {
    let addr = start(None);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut c = Client::connect(config(addr)).unwrap();
        // 2 000 statements of 1 KiB, each answered by 20 KiB.
        let sql = format!("SELECT repeat('x', 20000) /* {} */", "p".repeat(1000));
        let statements: Vec<(&str, &[Value])> =
            (0..2000).map(|_| (sql.as_str(), &[][..])).collect();
        let r = c.pipeline(&statements).unwrap();
        tx.send(r.iter().all(|r| r.is_ok()) && r.len() == 2000)
            .unwrap();
    });
    let ok = rx
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("the pipeline finishes");
    assert!(ok);
}

/// A statement run for many rows of parameters: all or none, one
/// transaction of its own outside a block, in the block inside one.
#[test]
fn execute_many_is_all_or_none() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE TABLE em (k INT PRIMARY KEY, v TEXT)", &[])
        .unwrap();
    let rows: Vec<[Value; 2]> = (0..5000)
        .map(|i| [Value::Int(i), Value::from("x")])
        .collect();
    let refs: Vec<&[Value]> = rows.iter().map(|r| &r[..]).collect();
    let sql = "INSERT INTO em VALUES ($1, $2)";
    assert_eq!(c.execute_many(sql, &refs).unwrap(), 5000);
    assert_eq!(c.status(), TxnStatus::Idle);
    let count = |c: &mut Client| c.rows("SELECT count(*) FROM em", &[]).unwrap()[0][0].clone();
    assert_eq!(count(&mut c), Value::Int(5000));

    // A duplicate key in the middle: none of them stays.
    let more: Vec<[Value; 2]> = (5000..6000)
        .chain([10])
        .chain(6000..7000)
        .map(|i| [Value::Int(i), Value::from("y")])
        .collect();
    let refs: Vec<&[Value]> = more.iter().map(|r| &r[..]).collect();
    match c.execute_many(sql, &refs) {
        Err(Error::Server(e)) => assert_eq!(e.code, "23505"),
        other => panic!("{other:?}"),
    }
    assert_eq!(c.status(), TxnStatus::Idle);
    assert_eq!(count(&mut c), Value::Int(5000));
    assert_eq!(c.execute_many(sql, &[]).unwrap(), 0);

    // Inside a block: in it, and a failure fails the block.
    c.execute("BEGIN", &[]).unwrap();
    assert_eq!(c.execute_many(sql, &refs[..1000]).unwrap(), 1000);
    assert_eq!(c.status(), TxnStatus::InBlock);
    assert!(c.execute_many(sql, &refs[..1]).is_err());
    assert_eq!(c.status(), TxnStatus::Failed);
    c.execute("ROLLBACK", &[]).unwrap();
    assert_eq!(count(&mut c), Value::Int(5000));
}

/// While the client handles a batch, the server produces the next
/// (PLAN.md §M14.20 W8): the rows after a pause are made before the
/// client asks for them.
#[test]
fn the_next_batch_is_made_while_the_client_reads() {
    let mut c = Client::connect(config(start_real(nucleus_server::Config::default()))).unwrap();
    let mut cur = c
        .cursor(
            "SELECT i, clock_timestamp() FROM generate_series(1, 20) i",
            &[],
            10,
        )
        .unwrap();
    let at = |row: Vec<Value>| match row[1] {
        Value::TimestampTz(t) => t,
        ref v => panic!("{v:?}"),
    };
    let tenth = at(cur.nth(9).unwrap().unwrap());
    std::thread::sleep(std::time::Duration::from_millis(300));
    let last = at(cur.nth(9).unwrap().unwrap());
    assert!(
        last - tenth < 150_000,
        "the 20th row made {} µs after the 10th",
        last - tenth
    );
    assert!(cur.next().is_none());
}

/// The batches a client asks for, of any size, row by row and columnar,
/// with what was read ahead kept or dropped (by hand: drivers ask for the
/// same size each time).
#[test]
fn batches_of_the_sizes_asked_for() {
    use std::io::{Read, Write};
    let addr = start_real(nucleus_server::Config::trust());
    let frame = |kind: u8, body: &[u8]| {
        let mut f = vec![kind];
        f.extend_from_slice(&(body.len() as u32).to_le_bytes());
        f.extend_from_slice(body);
        f
    };
    let string = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut hello = 7u16.to_le_bytes().to_vec();
    for part in ["nucleus", "", "nucleus", ""] {
        string(&mut hello, part);
    }
    s.write_all(&frame(b'H', &hello)).unwrap();
    // The kinds read up to the next S, K or R; a batch as `B<rows>`, a
    // run of rows as `D<count>`, K with its count.
    let upto = |s: &mut std::net::TcpStream| -> String {
        let mut seen = String::new();
        let mut rows = 0;
        loop {
            let mut head = [0u8; 5];
            s.read_exact(&mut head)
                .unwrap_or_else(|e| panic!("{e} after {seen:?} and {rows} rows"));
            let mut body = vec![0u8; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
            s.read_exact(&mut body).unwrap();
            if head[0] != b'D' && rows > 0 {
                seen += &format!("D{rows} ");
                rows = 0;
            }
            match head[0] {
                b'D' => rows += 1,
                b'B' => seen += &format!("B{} ", u32::from_le_bytes(body[..4].try_into().unwrap())),
                b'K' => {
                    let n = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
                    let count = u64::from_le_bytes(body[4 + n..].try_into().unwrap());
                    seen += &format!("K{count} ");
                }
                b'S' => return seen + "S",
                b'E' => return seen + &format!("E{:?}", String::from_utf8_lossy(&body)),
                b'R' => return seen + "R",
                b'C' | b'W' => {}
                k => seen += &format!("{} ", k as char),
            }
        }
    };
    assert_eq!(upto(&mut s), "R");
    let query = |s: &mut std::net::TcpStream, format: u8, fetch: u32| {
        let mut q = Vec::new();
        string(&mut q, "SELECT i, 'r' || i FROM generate_series(1, 35) i");
        q.push(format);
        q.extend_from_slice(&fetch.to_le_bytes());
        q.extend_from_slice(&0u16.to_le_bytes());
        s.write_all(&frame(b'Q', &q)).unwrap();
    };
    let ask =
        |s: &mut std::net::TcpStream, n: u32| s.write_all(&frame(b'F', &n.to_le_bytes())).unwrap();
    let stop = |s: &mut std::net::TcpStream| s.write_all(&frame(b'c', &[])).unwrap();
    for format in [0u8, 2] {
        let d = if format == 0 { 'D' } else { 'B' };
        // Fewer than read ahead, more, then the rest.
        query(&mut s, format, 10);
        assert_eq!(upto(&mut s), format!("{d}10 S"));
        ask(&mut s, 4);
        assert_eq!(upto(&mut s), format!("{d}4 S"));
        ask(&mut s, 3);
        assert_eq!(upto(&mut s), format!("{d}3 S"));
        ask(&mut s, 12);
        assert_eq!(upto(&mut s), format!("{d}12 S"));
        ask(&mut s, 0);
        assert_eq!(upto(&mut s), format!("{d}6 K35 R"));
        // Stopped: what was read ahead is not counted.
        query(&mut s, format, 10);
        assert_eq!(upto(&mut s), format!("{d}10 S"));
        ask(&mut s, 10);
        assert_eq!(upto(&mut s), format!("{d}10 S"));
        stop(&mut s);
        assert_eq!(upto(&mut s), "K20 R");
        // Exactly a batch more: no pause after it.
        query(&mut s, format, 25);
        assert_eq!(upto(&mut s), format!("{d}25 S"));
        ask(&mut s, 10);
        assert_eq!(upto(&mut s), format!("{d}10 K35 R"));
    }
}

/// `vector` (PLAN.md §M14.12) both ways: `Vec<f32>` as a parameter and a
/// result, as rows and as columnar batches, and the nearest by distance.
#[test]
fn vectors_both_ways() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE TABLE emb (id INT PRIMARY KEY, v vector(3))", &[])
        .unwrap();
    c.execute_many(
        "INSERT INTO emb VALUES ($1, $2)",
        &[
            &[Value::Int(1), Value::from(vec![1.0f32, 2.0, 3.0])][..],
            &[Value::Int(2), Value::from(vec![4.0f32, 6.0, 3.0])][..],
            &[Value::Int(3), Value::from(vec![-1.0f32, 0.5, 1e-7])][..],
        ],
    )
    .unwrap();
    let rows = c
        .rows(
            "SELECT id, v, v <-> $1 FROM emb ORDER BY v <-> $1 LIMIT 2",
            &[Value::from(vec![1.0f32, 2.0, 3.5])],
        )
        .unwrap();
    assert_eq!(rows[0][0], Value::Integer(1));
    assert_eq!(rows[0][1], Value::Vector(vec![1.0, 2.0, 3.0]));
    assert_eq!(rows[0][2], Value::Float(0.5));
    assert_eq!(rows[1][0], Value::Integer(3));
    assert_eq!(rows[0][1].to_string(), "[1,2,3]");
    let mut batches = c.batches("SELECT v FROM emb ORDER BY id", &[], 0).unwrap();
    assert_eq!(batches.columns()[0].ty, Type::Vector);
    let b = batches.next().unwrap().unwrap();
    assert_eq!(b.value(2, 0).unwrap(), Value::Vector(vec![-1.0, 0.5, 1e-7]));
    drop(batches);
    match c.execute(
        "INSERT INTO emb VALUES (4, $1)",
        &[Value::from(vec![1.0f32])],
    ) {
        Err(Error::Server(e)) => assert_eq!(e.code, "22000"),
        other => panic!("{other:?}"),
    }
}

/// `sparsevec` (PLAN.md §M14.12 V7) both ways: as a parameter and a
/// result, as rows and as columnar batches, and the nearest by distance.
#[test]
fn sparse_vectors_both_ways() {
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute(
        "CREATE TABLE sp (id INT PRIMARY KEY, v sparsevec(100000))",
        &[],
    )
    .unwrap();
    let sparse = |at: &[u32], values: &[f32]| Value::SparseVector {
        dims: 100_000,
        indices: at.to_vec(),
        values: values.to_vec(),
    };
    c.execute_many(
        "INSERT INTO sp VALUES ($1, $2)",
        &[
            &[Value::Int(1), sparse(&[0, 99_999], &[1.0, 2.0])][..],
            &[Value::Int(2), sparse(&[5], &[-3.5])][..],
            &[Value::Int(3), sparse(&[], &[])][..],
        ],
    )
    .unwrap();
    let rows = c
        .rows(
            "SELECT id, v, v <-> $1 FROM sp ORDER BY v <-> $1 LIMIT 2",
            &[sparse(&[0, 99_999], &[1.0, 2.5])],
        )
        .unwrap();
    assert_eq!(rows[0][0], Value::Integer(1));
    assert_eq!(rows[0][1], sparse(&[0, 99_999], &[1.0, 2.0]));
    assert_eq!(rows[0][2], Value::Float(0.5));
    assert_eq!(rows[1][0], Value::Integer(3));
    assert_eq!(rows[0][1].to_string(), "{1:1,100000:2}/100000");
    let mut batches = c.batches("SELECT v FROM sp ORDER BY id", &[], 0).unwrap();
    assert_eq!(batches.columns()[0].ty, Type::SparseVector);
    let b = batches.next().unwrap().unwrap();
    assert_eq!(b.value(1, 0).unwrap(), sparse(&[5], &[-3.5]));
    drop(batches);
    // A position past the dimensions is refused by the server's check.
    match c.execute(
        "INSERT INTO sp VALUES (4, $1)",
        &[Value::SparseVector {
            dims: 3,
            indices: vec![3],
            values: vec![1.0],
        }],
    ) {
        Err(Error::Server(e)) => assert_eq!(e.code, "22000"),
        other => panic!("{other:?}"),
    }
}

/// The database a client names is a branch of the server's (PLAN.md
/// §M14.13 B3): `nucleus` (the default) or `main` the main one, another
/// a branch made by `CREATE BRANCH`; one that does not exist is `3D000`,
/// told only after the login.
#[test]
fn the_database_named_is_a_branch() {
    let addr = start(None);
    let mut main = Client::connect(config(addr)).unwrap();
    main.execute("CREATE TABLE t (id int)", &[]).unwrap();
    main.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    main.execute("CREATE BRANCH dev", &[]).unwrap();
    let mut dev = Client::connect(Config {
        database: "dev".into(),
        ..config(addr)
    })
    .unwrap();
    dev.execute("INSERT INTO t VALUES (2)", &[]).unwrap();
    let count =
        |c: &mut Client| c.execute("SELECT count(*) FROM t", &[]).unwrap().rows[0][0].to_string();
    assert_eq!(count(&mut main), "1");
    assert_eq!(count(&mut dev), "2");
    let current = dev
        .execute("SELECT name FROM nc_catalog.branches WHERE current", &[])
        .unwrap();
    assert_eq!(current.rows[0][0].to_string(), "dev");
    let mut again = Client::connect(Config {
        database: "main".into(),
        ..config(addr)
    })
    .unwrap();
    assert_eq!(count(&mut again), "1");
    match Client::connect(Config {
        database: "nope".into(),
        ..config(addr)
    }) {
        Err(Error::Server(e)) => assert_eq!(e.code, "3D000"),
        other => panic!("{other:?}"),
    }
    match Client::connect(Config {
        database: "nope".into(),
        password: Some("wrong".into()),
        ..config(addr)
    }) {
        Err(Error::Server(e)) => assert_eq!(e.code, "28P01"),
        other => panic!("{other:?}"),
    }
}

/// Arrays of json and uuid (§M30 A9): both ways, in rows, in columnar
/// batches and by a binary `COPY` — each element says its type, the column
/// is told as an array of text.
#[test]
fn arrays_of_json_and_uuid() {
    let mut c = Client::connect(config(start(None))).unwrap();
    let docs = Value::Array(vec![
        Value::Json(r#"{"a": [1, "x"]}"#.into()),
        Value::Null,
        Value::Json("2".into()),
    ]);
    let ids = Value::Array(vec![Value::Uuid([7; 16]), Value::Null]);
    let rows = vec![
        vec![Value::Integer(1), docs.clone(), ids.clone()],
        vec![Value::Integer(2), Value::Null, Value::Array(vec![])],
    ];
    c.execute(
        "CREATE TABLE ja (id INT PRIMARY KEY, docs JSON[], ids UUID[])",
        &[],
    )
    .unwrap();
    for r in &rows {
        c.execute("INSERT INTO ja VALUES ($1, $2, $3)", r).unwrap();
    }
    let sql = "SELECT * FROM ja ORDER BY id";
    let r = c.execute(sql, &[]).unwrap();
    assert_eq!(r.rows, rows);
    assert_eq!(r.columns[1].ty, Type::Array(Box::new(Type::Text)));
    let mut back = Vec::new();
    let mut batches = c.batches(sql, &[], 0).unwrap();
    for b in &mut batches {
        let b = b.unwrap();
        for i in 0..b.rows() {
            back.push((0..3).map(|c| b.value(i, c).unwrap()).collect::<Vec<_>>());
        }
    }
    drop(batches);
    assert_eq!(back, rows);
    c.execute(
        "CREATE TABLE jb (id INT PRIMARY KEY, docs JSON[], ids UUID[])",
        &[],
    )
    .unwrap();
    assert_eq!(c.copy_rows("COPY jb FROM STDIN", rows.clone()).unwrap(), 2);
    let q = "SELECT * FROM jb ORDER BY id";
    assert_eq!(c.execute(q, &[]).unwrap().rows, rows);
    // An array of json where one of uuid is wanted.
    match c.execute("INSERT INTO ja VALUES (3, NULL, $1)", &[docs]) {
        Err(Error::Server(e)) => assert_eq!(e.code, "42846"),
        other => panic!("{other:?}"),
    }
}

/// Ranges (§M30 A6) are text to a client: in rows, in columnar batches, as
/// parameters and by a binary `COPY`.
#[test]
fn ranges_as_text() {
    let mut c = Client::connect(config(start(None))).unwrap();
    let text = |s: &str| Value::Text(s.into());
    let rows = vec![
        vec![
            Value::Integer(1),
            text("[1,5)"),
            Value::Array(vec![text("[2024-01-01,2024-01-03)"), Value::Null]),
        ],
        vec![Value::Integer(2), text("empty"), Value::Null],
        vec![Value::Integer(3), Value::Null, Value::Array(vec![])],
    ];
    for t in ["ra", "rb"] {
        let sql = format!("CREATE TABLE {t} (id INT PRIMARY KEY, r INT4RANGE, d DATERANGE[])");
        c.execute(&sql, &[]).unwrap();
    }
    for r in &rows {
        c.execute("INSERT INTO ra VALUES ($1, $2, $3)", r).unwrap();
    }
    let sql = "SELECT * FROM ra ORDER BY id";
    let r = c.execute(sql, &[]).unwrap();
    assert_eq!(r.rows, rows);
    assert_eq!(r.columns[1].ty, Type::Text);
    let mut back = Vec::new();
    let mut batches = c.batches(sql, &[], 0).unwrap();
    for b in &mut batches {
        let b = b.unwrap();
        for i in 0..b.rows() {
            back.push((0..3).map(|c| b.value(i, c).unwrap()).collect::<Vec<_>>());
        }
    }
    drop(batches);
    assert_eq!(back, rows);
    assert_eq!(c.copy_rows("COPY rb FROM STDIN", rows.clone()).unwrap(), 3);
    let q = "SELECT * FROM rb ORDER BY id";
    assert_eq!(c.execute(q, &[]).unwrap().rows, rows);
    let found = c
        .execute(
            "SELECT id FROM ra WHERE r @> $1::int AND r && $2",
            &[Value::Integer(4), text("[4,9]")],
        )
        .unwrap();
    assert_eq!(found.rows, vec![vec![Value::Integer(1)]]);
}

/// PLAN.md §M16 Q4: a collection's documents through `O` messages — every
/// request, in a transaction with a table, and the errors.
#[test]
fn documents_by_filter() {
    use nucleus_client::FindOptions;
    let mut c = Client::connect(config(start(None))).unwrap();
    c.execute("CREATE COLLECTION people", &[]).unwrap();
    c.execute("CREATE INDEX ON people (age)", &[]).unwrap();
    c.execute("CREATE TABLE audit (n INT)", &[]).unwrap();
    let mut p = c.collection("people");
    assert_eq!(
        p.insert_one(r#"{"_id": 1, "name": "ann", "age": 34}"#)
            .unwrap(),
        Value::Json("1".into())
    );
    let ids = p
        .insert_many(&[
            r#"{"_id": 2, "name": "bob", "age": 25, "tags": ["x"]}"#,
            r#"{"_id": 3, "name": "cy", "age": 40}"#,
        ])
        .unwrap();
    assert_eq!(ids, vec![Value::Json("2".into()), Value::Json("3".into())]);
    // A find: filter, projection, sort, skip, limit.
    let options = FindOptions {
        projection: r#"{"name": 1, "_id": 0}"#.into(),
        sort: r#"{"age": -1}"#.into(),
        skip: 1,
        limit: 1,
    };
    assert_eq!(
        p.find(r#"{"age": {"$gte": 25}}"#, &options).unwrap(),
        vec![r#"{"name": "ann"}"#]
    );
    assert_eq!(p.count(r#"{"age": {"$gt": 30}}"#).unwrap(), 2);
    assert_eq!(p.count("").unwrap(), 3);
    assert_eq!(p.find_one(r#"{"name": "zed"}"#).unwrap(), None);
    // Updates: matched, modified, the upserted id.
    let u = p
        .update_many("{}", r#"{"$max": {"age": 30}}"#, false)
        .unwrap();
    assert_eq!((u.matched, u.modified, u.upserted_id), (3, 1, None));
    let u = p
        .update_one(r#"{"name": "dan"}"#, r#"{"$set": {"age": 5}}"#, true)
        .unwrap();
    assert_eq!((u.matched, u.modified), (0, 0));
    assert!(u.upserted_id.is_some());
    let u = p
        .replace_one(r#"{"_id": 3}"#, r#"{"name": "cyrus"}"#, false)
        .unwrap();
    assert_eq!((u.matched, u.modified), (1, 1));
    assert_eq!(
        p.find_one(r#"{"_id": 3}"#).unwrap().unwrap(),
        r#"{"_id": 3, "name": "cyrus"}"#
    );
    // A replacement is not an update, nor the reverse.
    assert!(
        matches!(p.update_one("{}", r#"{"name": "x"}"#, false), Err(Error::Server(e)) if e.code == "22023")
    );
    assert!(
        matches!(p.replace_one("{}", r#"{"$set": {"a": 1}}"#, false), Err(Error::Server(e)) if e.code == "22023")
    );
    assert!(matches!(
        p.find(r#"{"a": {"$where": "1"}}"#, &FindOptions::default()),
        Err(Error::Server(_))
    ));
    assert_eq!(p.delete_one(r#"{"age": {"$gte": 30}}"#).unwrap(), 1);
    assert_eq!(p.delete_many("{}").unwrap(), 3);
    // In a transaction with a table: both rolled back, then both kept.
    for commit in [false, true] {
        c.execute("BEGIN", &[]).unwrap();
        c.execute("INSERT INTO audit VALUES (1)", &[]).unwrap();
        c.collection("people").insert_one(r#"{"_id": 9}"#).unwrap();
        assert_eq!(c.status(), TxnStatus::InBlock);
        c.execute(if commit { "COMMIT" } else { "ROLLBACK" }, &[])
            .unwrap();
        let n = c.collection("people").count("{}").unwrap();
        let rows = c.rows("SELECT count(*) FROM audit", &[]).unwrap();
        assert_eq!(
            (n, rows[0][0].clone()),
            (u64::from(commit), Value::Int(i64::from(commit)))
        );
    }
    // No such collection: the server's error.
    assert!(matches!(c.collection("nope").count("{}"), Err(Error::Server(e)) if e.code == "42P01"));
}

/// Streams over the protocol (PLAN.md §M16.5 S4): a producer appending,
/// two consumers of one group processing every entry exactly once with
/// their work, a wait woken by another connection's commit (the `w`
/// message, no transaction held), a consumer's error rolling back.
#[test]
fn streams_over_the_protocol() {
    let addr = start(None);
    let mut c = Client::connect(config(addr)).unwrap();
    c.execute(
        "CREATE STREAM jobs (name TEXT NOT NULL, n INT); \
         CREATE TABLE done (seq BIGINT PRIMARY KEY, name TEXT, by_consumer INT)",
        &[],
    )
    .unwrap();
    // Nothing yet: the wait runs out, the newest seq 0.
    assert_eq!(c.stream_of("jobs").wait(0, 30).unwrap(), 0);
    // Woken by a commit on another connection.
    let woken = std::thread::spawn(move || {
        let mut w = Client::connect(config(addr)).unwrap();
        let began = std::time::Instant::now();
        let n = w.stream_of("jobs").wait(0, 20_000).unwrap();
        (n, began.elapsed(), w.status())
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    for i in 0..30 {
        c.stream_of("jobs")
            .append(
                &["name", "n"],
                &[Value::Text(format!("job{i}")), Value::Int(i)],
            )
            .unwrap();
    }
    let (n, took, status) = woken.join().unwrap();
    assert!(n >= 1, "{n}");
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    assert_eq!(status, TxnStatus::Idle);
    // Two consumers of one group, each batch's work committed with it.
    let consumers: Vec<_> = (0..2)
        .map(|k| {
            std::thread::spawn(move || {
                let mut w = Client::connect(config(addr)).unwrap();
                let mut seen = 0;
                loop {
                    let got = w
                        .stream_of("jobs")
                        .process("workers", 4, 50, |c, rows| {
                            for r in rows {
                                c.execute(
                                    "INSERT INTO done VALUES ($1, $2, $3)",
                                    &[r[0].clone(), r[2].clone(), Value::Int(k)],
                                )?;
                            }
                            Ok(())
                        })
                        .unwrap();
                    if got == 0 {
                        return seen;
                    }
                    seen += got;
                }
            })
        })
        .collect();
    let seen: usize = consumers.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(seen, 30);
    let rows = c
        .rows(
            "SELECT count(*), count(DISTINCT seq), min(seq), max(seq) FROM done",
            &[],
        )
        .unwrap();
    assert_eq!(
        rows,
        [[
            Value::Int(30),
            Value::Int(30),
            Value::Int(1),
            Value::Int(30)
        ]]
    );
    assert_eq!(c.stream_of("jobs").position("workers").unwrap(), 30);
    // A consumer's error: its work and the position rolled back.
    c.stream_of("jobs")
        .append(&["name"], &[Value::Text("bad".into())])
        .unwrap();
    let e = c
        .stream_of("jobs")
        .process("workers", 10, 0, |c, _| {
            c.execute("INSERT INTO done VALUES (99, 'x', 0)", &[])?;
            Err(Error::Protocol("the work failed".into()))
        })
        .unwrap_err();
    assert!(matches!(e, Error::Protocol(_)), "{e:?}");
    assert_eq!(c.status(), TxnStatus::Idle);
    assert_eq!(c.stream_of("jobs").position("workers").unwrap(), 30);
    assert_eq!(
        c.rows("SELECT count(*) FROM done WHERE seq = 99", &[])
            .unwrap(),
        [[Value::Int(0)]]
    );
    // A stream that is not there, and a table that is not a stream.
    let e = c.stream_of("nowhere").wait(0, 10).unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "42P01"), "{e:?}");
    let e = c.stream_of("done").wait(0, 10).unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "42809"), "{e:?}");
    // The session goes on.
    assert_eq!(c.rows("SELECT 1::bigint", &[]).unwrap(), [[Value::Int(1)]]);
}

/// Task queues over the protocol (PLAN.md §M16.5 S7): tasks added, a
/// priority first, three workers processing every task exactly once with
/// its work, a failing task retried and then a dead letter, a stale
/// attempt refused.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn queues_over_the_protocol() {
    // On the real clock: a failed task's backoff runs out.
    let addr = start_real(nucleus_server::Config::default());
    let mut c = Client::connect(config(addr)).unwrap();
    c.execute(
        "CREATE QUEUE tasks (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond'); \
         CREATE TABLE worked (id BIGINT PRIMARY KEY, kind TEXT, by_worker INT)",
        &[],
    )
    .unwrap();
    let mut q = c.queue_of("tasks");
    // A priority first, then in order; taken under a lease, finished.
    let first = q.add(&["kind"], &[Value::Text("one".into())]).unwrap();
    let urgent = q
        .add(
            &["kind", "priority"],
            &[Value::Text("urgent".into()), Value::Integer(-1)],
        )
        .unwrap();
    let taken = q.take(1, Some(60_000)).unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(
        (taken[0].id, taken[0].attempt, &taken[0].values),
        (urgent, 1, &vec![Value::Text("urgent".into())])
    );
    q.finish(&taken[0]).unwrap();
    let again = q.take(5, None).unwrap();
    assert_eq!(again.iter().map(|t| t.id).collect::<Vec<_>>(), [first]);
    // Failed: available again (attempt 2); its old attempt refused.
    assert_eq!(
        q.fail(&again[0], Some("try later"), Some(0)).unwrap(),
        "retry"
    );
    let retried = q.take(1, None).unwrap();
    assert_eq!(retried[0].attempt, 2);
    let e = q.finish(&again[0]).unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "55000"), "{e:?}");
    assert_eq!(q.fail(&retried[0], None, None).unwrap(), "dead");
    // Three workers, 40 tasks, one of them failing its work every time.
    for i in 0..40 {
        let kind = if i == 7 {
            "bad".to_string()
        } else {
            format!("t{i}")
        };
        q.add(&["kind"], &[Value::Text(kind)]).unwrap();
    }
    let workers: Vec<_> = (0..3)
        .map(|w| {
            std::thread::spawn(move || {
                let mut c = Client::connect(config(addr)).unwrap();
                let mut finished = 0;
                for _ in 0..1000 {
                    let left = c.rows("SELECT count(*) FROM tasks", &[]).unwrap();
                    if left == [[Value::Int(0)]] {
                        break;
                    }
                    finished += c
                        .queue_of("tasks")
                        .process(3, None, |c, task| {
                            let Value::Text(kind) = &task.values[0] else {
                                panic!("{task:?}")
                            };
                            c.execute(
                                "INSERT INTO worked VALUES ($1, $2, $3)",
                                &[
                                    Value::Int(task.id),
                                    Value::Text(kind.clone()),
                                    Value::Integer(w),
                                ],
                            )?;
                            if kind == "bad" {
                                return Err(Error::Protocol("bad work".into()));
                            }
                            Ok(())
                        })
                        .unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                finished
            })
        })
        .collect();
    let finished: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
    assert_eq!(finished, 39);
    assert_eq!(
        c.rows("SELECT count(*), count(DISTINCT id) FROM worked", &[])
            .unwrap(),
        [[Value::Int(39), Value::Int(39)]],
        "each task's work once, the failing one's rolled back"
    );
    assert_eq!(
        c.rows(
            "SELECT kind, attempts, error FROM tasks_dead ORDER BY seq",
            &[]
        )
        .unwrap(),
        [
            [
                Value::Text("one".into()),
                Value::Integer(2),
                Value::Text("failed on attempt 2".into())
            ],
            [
                Value::Text("bad".into()),
                Value::Integer(2),
                Value::Text("protocol error: bad work".into())
            ]
        ]
    );
    // A conflict at the commit runs the work again: twice, the task once.
    c.execute(
        "CREATE TABLE counted (id INT PRIMARY KEY, n INT); INSERT INTO counted VALUES (1, 0)",
        &[],
    )
    .unwrap();
    c.queue_of("tasks")
        .add(&["kind"], &[Value::Text("counted".into())])
        .unwrap();
    let mut other = Client::connect(config(addr)).unwrap();
    let mut tries = 0;
    let done = c
        .queue_of("tasks")
        .process(1, None, |c, _| {
            tries += 1;
            c.execute("UPDATE counted SET n = n + 1 WHERE id = 1", &[])?;
            if tries == 1 {
                other.execute("UPDATE counted SET n = n + 100 WHERE id = 1", &[])?;
            }
            Ok(())
        })
        .unwrap();
    assert_eq!((done, tries), (1, 2));
    assert_eq!(
        c.rows("SELECT n FROM counted", &[]).unwrap(),
        [[Value::Integer(101)]]
    );
    let e = c.queue_of("nowhere").take(1, None).unwrap_err();
    assert!(matches!(&e, Error::Server(s) if s.code == "42P01"), "{e:?}");
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_subscription_keeps_its_result_as_commits_change_it() {
    let addr = start(None);
    let mut c = Client::connect(config(addr)).unwrap();
    let mut w = Client::connect(config(addr)).unwrap();
    c.execute(
        "CREATE TABLE tasks (id int PRIMARY KEY, title text, done boolean); \
         INSERT INTO tasks VALUES (1, 'a', false), (2, 'b', true)",
        &[],
    )
    .unwrap();
    let mut s = c
        .subscribe(
            "SELECT id, title FROM tasks WHERE done = $1 ORDER BY id",
            &[Value::Bool(false)],
        )
        .unwrap();
    assert_eq!(
        s.columns()
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "title"]
    );
    assert_eq!(s.rows(), [vec![Value::Integer(1), Value::Text("a".into())]]);
    let first = s.at();
    assert!(s.changes(&mut c, 0).unwrap().is_empty());
    w.execute("INSERT INTO tasks VALUES (3, 'c', false)", &[])
        .unwrap();
    w.execute("UPDATE tasks SET title = 'A' WHERE id = 1", &[])
        .unwrap();
    let mut seen = Vec::new();
    while s.rows().len() != 2 || s.rows().iter().any(|r| r[1] == Value::Text("a".into())) {
        seen.extend(s.changes(&mut c, 5000).unwrap());
    }
    assert!(s.at() > first);
    let mut rows = s.rows().to_vec();
    rows.sort_by_key(|r| match r[0] {
        Value::Integer(n) => n,
        _ => 0,
    });
    assert_eq!(
        rows,
        [
            vec![Value::Integer(1), Value::Text("A".into())],
            vec![Value::Integer(3), Value::Text("c".into())]
        ]
    );
    assert!(seen.contains(&nucleus_client::Change {
        diff: -1,
        row: vec![Value::Integer(1), Value::Text("a".into())]
    }));
    // Waiting, then woken by another session's commit.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            w.execute("UPDATE tasks SET done = true WHERE id = 3", &[])
                .unwrap();
        });
        let t0 = std::time::Instant::now();
        let got = s.changes(&mut c, 10_000).unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(
            got,
            [nucleus_client::Change {
                diff: -1,
                row: vec![Value::Integer(3), Value::Text("c".into())]
            }]
        );
    });
    let name = s.name().to_string();
    s.close(&mut c).unwrap();
    let Err(Error::Server(e)) = c.execute(&format!("CHANGES {name}"), &[]) else {
        panic!()
    };
    assert_eq!(e.code, "42704");
}

/// An answer slower than the handshake's timeout still comes: the read
/// timeout is put back on the handle the reads use (gh #51: on Windows a
/// timeout set on a clone stays the clone's, and every call longer than
/// the handshake's 1 s failed — forwards between nodes among them).
#[test]
fn an_answer_slower_than_the_handshakes_timeout_comes() {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let server = start(None);
    // A proxy holding each of the server's answers 500 ms once the
    // connection is 300 ms old (its handshake long done).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut upstream = std::net::TcpStream::connect(server).unwrap();
            let born = Instant::now();
            let (mut c2, mut u2) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = u2.read(&mut buf) {
                    if born.elapsed() > Duration::from_millis(300) {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    if c2.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = c2.shutdown(std::net::Shutdown::Both);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut client, &mut upstream);
                let _ = upstream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    let mut c = Client::connect(Config {
        hello_timeout: Some(Duration::from_millis(200)),
        read_timeout: Some(Duration::from_secs(10)),
        ..config(addr)
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(350));
    let t = Instant::now();
    c.execute("SELECT 1", &[]).unwrap();
    assert!(
        t.elapsed() >= Duration::from_millis(400),
        "{:?}",
        t.elapsed()
    );
}

/// A query that runs for minutes unless something stops it.
const LONG: &str = "SELECT count(*) FROM generate_series(1, 100000) a, \
                    generate_series(1, 100000) b WHERE a.a + b.b = -1";

fn code(r: Result<nucleus_client::Reply, Error>) -> String {
    match r {
        Err(Error::Server(e)) => e.code,
        other => panic!("{other:?}"),
    }
}

/// A statement given up from another thread ends with `57014`, whatever
/// it does — reading, joining, waiting on a stream, taking a `COPY`'s
/// data — and the session goes on.
#[test]
fn a_running_statement_is_cancelled() {
    let mut c = Client::connect(config(start_real(nucleus_server::Config::default()))).unwrap();
    c.execute("CREATE STREAM s (v INT)", &[]).unwrap();
    c.execute("CREATE TABLE watched (id INT PRIMARY KEY)", &[])
        .unwrap();
    c.execute("SUBSCRIBE w AS SELECT id FROM watched", &[])
        .unwrap();
    for sql in [
        LONG,
        "SELECT stream_wait('s', 0, 60000)",
        "CHANGES w WAIT 60000",
    ] {
        let token = c.cancel_token().unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            token.cancel().unwrap()
        });
        let started = Instant::now();
        assert_eq!(code(c.execute(sql, &[])), "57014", "{sql}");
        assert!(t.join().unwrap(), "{sql}");
        assert!(started.elapsed() < Duration::from_secs(5), "{sql}");
        assert_eq!(c.status(), TxnStatus::Idle);
        assert_eq!(c.rows("SELECT 1", &[]).unwrap().len(), 1);
    }
    // A wait on a stream asked for by its own message.
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        token.cancel().unwrap()
    });
    match c.wait_stream("s", 0, 60_000) {
        Err(Error::Server(e)) => assert_eq!(e.code, "57014"),
        other => panic!("{other:?}"),
    }
    assert!(t.join().unwrap());
    // A COPY whose data keeps coming.
    c.execute("CREATE TABLE copied (id INT PRIMARY KEY)", &[])
        .unwrap();
    struct Slow(Option<nucleus_client::CancelToken>, u32);
    impl std::io::Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1 += 1;
            if self.1 == 20 {
                assert!(self.0.take().unwrap().cancel().unwrap());
            }
            if self.1 > 40 {
                return Ok(0);
            }
            let line = format!("{}\n", self.1);
            buf[..line.len()].copy_from_slice(line.as_bytes());
            Ok(line.len())
        }
    }
    let token = c.cancel_token();
    match c.copy_in("COPY copied FROM STDIN", &mut Slow(token, 0)) {
        Err(Error::Server(e)) => assert_eq!(e.code, "57014"),
        other => panic!("{other:?}"),
    }
    let n = c.rows("SELECT count(*) FROM copied", &[]).unwrap();
    assert_eq!(n[0][0], Value::Int(0));
    // In a transaction block: the block has failed, the session has not.
    c.execute("BEGIN", &[]).unwrap();
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        token.cancel().unwrap()
    });
    assert_eq!(code(c.execute(LONG, &[])), "57014");
    assert!(t.join().unwrap());
    assert_eq!(c.status(), TxnStatus::Failed);
    c.execute("ROLLBACK", &[]).unwrap();
    assert_eq!(c.rows("SELECT 1", &[]).unwrap().len(), 1);
}

/// A cancellation names one statement: late it stops nothing, and what
/// runs in that statement's place then least of all; early it waits for
/// its own.
#[test]
fn a_cancellation_stops_its_own_statement_alone() {
    let mut c = Client::connect(config(start_real(nucleus_server::Config::default()))).unwrap();
    let first = c.cancel_token().unwrap();
    c.execute("SELECT 1", &[]).unwrap();
    assert!(!first.cancel().unwrap(), "answered already");
    // The first's token used over and over while the second runs.
    let t = std::thread::spawn(move || (0..50).any(|_| first.cancel().unwrap()));
    let n = c
        .rows(
            "SELECT count(*) FROM generate_series(1, 3000) a, generate_series(1, 1000) b",
            &[],
        )
        .unwrap();
    assert_eq!(n[0][0], Value::Int(3_000_000));
    assert!(!t.join().unwrap(), "the second taken for the first");
    // Early: the next statement, and not the one after it.
    let next = c.cancel_token().unwrap();
    assert!(next.cancel().unwrap());
    assert_eq!(code(c.execute("SELECT 1", &[])), "57014");
    assert_eq!(c.rows("SELECT 1", &[]).unwrap().len(), 1);
    // Another session's statements are out of its reach.
    let mut other = Client::connect(c.config().clone()).unwrap();
    let mine = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || mine.cancel().unwrap());
    assert_eq!(other.rows("SELECT 1", &[]).unwrap().len(), 1);
    assert!(t.join().unwrap());
    assert_eq!(code(c.execute("SELECT 1", &[])), "57014");
}

/// Of statements sent one after another in one request, the ones after a
/// cancelled one do not run; what committed before stays.
#[test]
fn a_cancelled_request_runs_no_further() {
    let mut c = Client::connect(config(start_real(nucleus_server::Config::default()))).unwrap();
    c.execute("CREATE TABLE t (id INT PRIMARY KEY)", &[])
        .unwrap();
    let token = c.cancel_token().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        token.cancel().unwrap()
    });
    let r = c
        .query(
            &format!("INSERT INTO t VALUES (1); {LONG}; INSERT INTO t VALUES (2)"),
            &[],
            Format::Typed,
        )
        .unwrap();
    assert!(t.join().unwrap());
    assert_eq!(r.len(), 2);
    assert_eq!(r[1].as_ref().unwrap_err().code, "57014");
    let rows = c.rows("SELECT id FROM t", &[]).unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
}

/// A server that asks for the password and never proves it knows it is not
/// the one meant (RFC 5802 §5).
#[test]
fn a_server_without_a_proof_is_refused() {
    use std::io::{Read, Write};
    let text = |s: &str| {
        let mut out = (s.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(s.as_bytes());
        out
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let served = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut out = conn.try_clone().unwrap();
        let mut read = || {
            let mut head = [0; 5];
            conn.read_exact(&mut head).unwrap();
            let mut body = vec![0; u32::from_le_bytes(head[1..].try_into().unwrap()) as usize];
            conn.read_exact(&mut body).unwrap();
            body
        };
        let mut send = |kind: u8, body: &[u8]| {
            let mut m = vec![kind];
            m.extend_from_slice(&(body.len() as u32).to_le_bytes());
            m.extend_from_slice(body);
            // The client may have left.
            let _ = out.write_all(&m);
        };
        read();
        send(b'A', &text("SCRAM-SHA-256"));
        let first = String::from_utf8(read()[4..].to_vec()).unwrap();
        let nonce = first.split_once("r=").unwrap().1;
        send(b'A', &text(&format!("r={nonce}x,s=c2FsdA==,i=4096")));
        read();
        let mut welcome = 17u16.to_le_bytes().to_vec();
        welcome.extend(text("impostor"));
        welcome.extend([0; 4 + 1 + 16]);
        send(b'W', &welcome);
        send(b'R', b"I\0\0\0\0\0\0\0\0");
    });
    let got = Client::connect(Config {
        password: Some("nucleus".into()),
        ..config(addr)
    });
    match got {
        Err(Error::Protocol(m)) => assert!(m.contains("could not prove"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("logged in to an impostor"),
    }
    served.join().unwrap();
}

/// What a server is, asked without a login: that it is nucleus and what it
/// speaks; its release where it may be told, and nothing else.
#[test]
fn what_a_server_is() {
    use nucleus_client::{Found, identify};
    use std::io::{Read, Write};
    let wait = Duration::from_secs(5);
    let addr = start(Some("secret"));
    let asked = || match identify("127.0.0.1", addr.port(), wait).unwrap() {
        Found::Nucleus(i) => i,
        other => panic!("{other:?}"),
    };
    let i = asked();
    assert_eq!((i.oldest, i.newest), (1, nucleus_client::PROTOCOL_VERSION));
    assert_eq!((i.tls, i.release), (false, None));
    let mut root = Client::connect(Config {
        password: Some("secret".into()),
        ..config(addr)
    })
    .unwrap();
    root.execute("ALTER DATABASE nucleus SET show_release = on", &[])
        .unwrap();
    assert_eq!(asked().release.as_deref(), Some(env!("CARGO_PKG_VERSION")));

    // What else may listen: answers `with` after the question.
    let other = |with: Vec<u8>| {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 64]);
            let _ = s.write_all(&with);
            // (Kept open: one that says too little is not waited for.)
            std::thread::sleep(Duration::from_secs(2));
        });
        identify("127.0.0.1", port, Duration::from_millis(500))
    };
    let mut older = Vec::new();
    for s in ["08P01", "expected Hello"] {
        older.extend_from_slice(&(s.len() as u32).to_le_bytes());
        older.extend_from_slice(s.as_bytes());
    }
    let mut framed = vec![b'E'];
    framed.extend_from_slice(&(older.len() as u32).to_le_bytes());
    framed.extend_from_slice(&older);
    assert_eq!(other(framed).unwrap(), Found::Older);
    for stranger in [
        b"SSH-2.0-OpenSSH_9.9\r\n".to_vec(),
        b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(),
        vec![b'i', 255, 255, 255, 255],
        vec![b'i', 3, 0, 0, 0, 1, 2, 3],
    ] {
        match other(stranger) {
            Err(Error::Protocol(e)) => assert!(e.contains("not a nucleus server"), "{e}"),
            r => panic!("{r:?}"),
        }
    }
    assert!(matches!(other(Vec::new()), Err(Error::Io(_))));
}
