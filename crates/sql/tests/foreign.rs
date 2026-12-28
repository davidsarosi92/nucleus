// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Federation's core (PLAN.md §M24 X1, X2): servers, user mappings,
//! foreign tables, files read by name, what is sent to a connector and
//! what may be read — through a connector of rows in its options.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use nucleus_kv::{Database, Kv, Options as KvOptions};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::foreign::*;
use nucleus_sql::ext::{DataType, Error, Registry, Result, Row, Sel, Value, Vector, VectorBuilder};
use nucleus_sql::{Output, Session};

type Seen = Vec<(std::thread::ThreadId, Request, Option<String>)>;

/// The requests the `memory` connector was sent, by the thread that sent
/// them, and the secrets it saw.
fn seen() -> &'static Mutex<Seen> {
    static S: OnceLock<Mutex<Seen>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Rows from its options: `columns 'a int, b text'`, `rows '1,x;2,y'`
/// (`~` a NULL).  Equality is exact, ranges inexact, LIKE not sent.  It
/// reads only the columns asked (the others NULL) and stops at the limit.
struct Memory;

fn columns_of(o: &Options) -> Result<Vec<SourceColumn>> {
    let spec = o
        .get("columns")
        .ok_or_else(|| Error::invalid_parameter("option columns is required"))?;
    spec.split(',')
        .map(|c| {
            let mut it = c.split_whitespace();
            let name = it.next().unwrap_or("").to_string();
            let ty = match it.next() {
                Some("int") => DataType::BigInt,
                Some("text") => DataType::Text,
                Some("date") => DataType::Date,
                t => return Err(Error::invalid_parameter(format!("type {t:?}"))),
            };
            Ok(SourceColumn {
                name,
                ty,
                nullable: true,
            })
        })
        .collect()
}

impl Connector for Memory {
    fn name(&self) -> &str {
        "memory"
    }
    fn extensions(&self) -> &[&str] {
        &["mem"]
    }
    fn check(&self, o: &Options) -> Result<()> {
        if o.get("bad").is_some() {
            return Err(Error::invalid_parameter("option bad is bad"));
        }
        Ok(())
    }
    fn locations(&self, o: &Options) -> Vec<Location> {
        let mut out = Vec::new();
        if let Some(u) = o.get("url") {
            out.push(Location::Url(u.into()));
        }
        if let Some(p) = o.get("location") {
            out.push(Location::Path(p.into()));
        }
        out
    }
    fn bid(&self, _: &Options, _: &[SourceColumn], c: &Conjunct) -> Support {
        match c {
            Conjunct::Compare { op: Op::Eq, .. }
            | Conjunct::In { .. }
            | Conjunct::IsNull { .. }
            | Conjunct::Bloom { .. } => Support::Exact,
            Conjunct::Compare { .. } => Support::Inexact,
            Conjunct::Like { .. } => Support::No,
        }
    }
    fn sorts(&self, o: &Options, _: &[SourceColumn], order: &[Order]) -> bool {
        o.get("sorts").is_some() && order.iter().all(|k| matches!(k.key, OrderKey::Column(_)))
    }
    fn estimate(&self, o: &Options) -> Option<f64> {
        o.get("rows").map(|r| r.split(';').count() as f64)
    }
    fn columns(&self, _: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        columns_of(o)
    }
    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        seen().lock().unwrap().push((
            std::thread::current().id(),
            req.clone(),
            cx.secret().map(|s| s.expose().to_string()),
        ));
        if let Some(ms) = o.get("delay_ms") {
            std::thread::sleep(std::time::Duration::from_millis(ms.parse().unwrap()));
        }
        let declared = columns_of(o)?;
        let mut out: Vec<Row> = Vec::new();
        for line in o
            .get("rows")
            .unwrap_or("")
            .split(';')
            .filter(|l| !l.is_empty())
        {
            let fields: Vec<&str> = line.split(',').collect();
            let row: Row = cols
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    if !req.reads(i) {
                        return Value::Null;
                    }
                    let at = declared.iter().position(|d| d.name == c.name);
                    match at.and_then(|j| fields.get(j)) {
                        None | Some(&"~") => Value::Null,
                        // As text: the core casts to the column's type.
                        Some(f) => Value::Text(f.to_string()),
                    }
                })
                .collect();
            // Exact conjuncts on typed values.
            let typed: Row = row
                .iter()
                .zip(cols)
                .map(|(v, c)| v.clone().cast(c.ty).unwrap_or(Value::Null))
                .collect();
            let all = req.conjuncts.iter().all(|c| match c {
                Conjunct::Compare { op: Op::Eq, .. }
                | Conjunct::In { .. }
                | Conjunct::IsNull { .. }
                | Conjunct::Bloom { .. } => matches(c, &typed),
                _ => true,
            });
            if all {
                out.push(row);
            }
            if req.order.is_empty() && req.limit.is_some_and(|l| out.len() as u64 >= l) {
                break;
            }
        }
        if !req.order.is_empty() {
            // A top-n: by the keys (whole numbers and text), the first
            // `limit`.
            let key = |r: &Row, o: &Order| -> (bool, i64, String) {
                let v = r[o.column()]
                    .clone()
                    .cast(cols[o.column()].ty)
                    .unwrap_or(Value::Null);
                match v {
                    Value::Null => (true, 0, String::new()),
                    Value::Int(n) => (false, n, String::new()),
                    v => (false, 0, v.render()),
                }
            };
            out.sort_by(|a, b| {
                for o in &req.order {
                    let (ka, kb) = (key(a, o), key(b, o));
                    let ord = match (ka.0, kb.0) {
                        (true, true) => std::cmp::Ordering::Equal,
                        (true, false) => {
                            if o.nulls_first {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            }
                        }
                        (false, true) => {
                            if o.nulls_first {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            }
                        }
                        _ => {
                            let c = (ka.1, ka.2).cmp(&(kb.1, kb.2));
                            if o.desc { c.reverse() } else { c }
                        }
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                std::cmp::Ordering::Equal
            });
            out.truncate(req.limit.unwrap_or(u64::MAX) as usize);
        }
        Ok(Box::new(out.into_iter().map(Ok)))
    }
    fn tables(&self, _: &Context, o: &Options, schema: &str) -> Result<Vec<RemoteTable>> {
        let mk = |name: &str| RemoteTable {
            name: name.into(),
            columns: columns_of(o).unwrap(),
            options: vec![("remote".into(), format!("{schema}.{name}"))],
        };
        Ok(vec![mk("orders"), mk("lines"), mk("notes")])
    }
}

/// `memory`'s rows as columns (`Connector::scan_columns`): a part every
/// two rows, the integers and text typed, the dates text the core casts
/// (and no condition on them sent: checked by the core).  Its reads as
/// columns counted in `columnar_reads`.
struct Columnar;

fn columnar_reads() -> &'static Mutex<Vec<Request>> {
    static S: OnceLock<Mutex<Vec<Request>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

impl Connector for Columnar {
    fn name(&self) -> &str {
        "columnar"
    }
    fn locations(&self, _: &Options) -> Vec<Location> {
        Vec::new()
    }
    fn bid(&self, o: &Options, c: &[SourceColumn], j: &Conjunct) -> Support {
        if c[j.column()].ty == DataType::Date {
            return Support::No;
        }
        Memory.bid(o, c, j)
    }
    fn estimate(&self, o: &Options) -> Option<f64> {
        Memory.estimate(o)
    }
    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        Memory.columns(cx, o)
    }
    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        Memory.scan(cx, o, cols, req)
    }
    fn batches(&self, _: &Options) -> bool {
        true
    }
    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        columnar_reads().lock().unwrap().push(req.clone());
        // Memory's rows (its exact conditions applied), every column read.
        let all = Request {
            columns: req.columns.clone(),
            conjuncts: Vec::new(),
            limit: None,
            order: Vec::new(),
            aggregate: None,
            join: None,
            sample: None,
        };
        let rows: Vec<Row> = Memory.scan(cx, o, cols, &all)?.collect::<Result<_>>()?;
        let mut parts: Vec<Part> = Vec::new();
        for chunk in rows.chunks(2) {
            let mut vectors = Vec::new();
            for (i, c) in cols.iter().enumerate() {
                if c.ty == DataType::Date {
                    vectors.push(Vector::Values(chunk.iter().map(|r| r[i].clone()).collect()));
                    continue;
                }
                let mut b = VectorBuilder::new(c.ty, chunk.len());
                for r in chunk {
                    match &r[i] {
                        Value::Null => b.push_null(),
                        Value::Text(t) => b.push_text(t)?,
                        v => b.push(v.clone()),
                    }
                }
                vectors.push(b.finish());
            }
            let sel = select(&req.conjuncts, &vectors, Sel::All(chunk.len()));
            let batch = Columns {
                len: chunk.len(),
                vectors,
                sel,
            };
            parts.push(Box::new(std::iter::once(Ok(batch))));
        }
        Ok(Some(parts))
    }
}

fn registry() -> Arc<Registry> {
    static R: OnceLock<Arc<Registry>> = OnceLock::new();
    R.get_or_init(|| {
        let mut r = Registry::builtin();
        r.add_connector(Arc::new(Memory)).unwrap();
        r.add_connector(Arc::new(Columnar)).unwrap();
        Arc::new(r)
    })
    .clone()
}

fn session() -> Session {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            KvOptions::default(),
        )
        .unwrap(),
    );
    let mut s = Session::with_registry(db, registry());
    // (`sent` counts this thread's requests: under load another worker may
    // be the first to a scan.)
    s.execute("SET parallel_workers = 1").unwrap();
    s
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    match s
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .pop()
    {
        Some(Output::Rows { rows, .. }) => rows
            .iter()
            .map(|r| r.iter().map(|v| v.render()).collect())
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn err(s: &mut Session, sql: &str) -> Error {
    match s.execute(sql) {
        Ok(o) => panic!("{sql}: expected an error, got {o:?}"),
        Err(e) => e,
    }
}

fn plan(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|r| r.join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What this thread sent before is forgotten; the other tests, which run
/// at the same time, still look for theirs.
fn forget() {
    let me = std::thread::current().id();
    seen().lock().unwrap().retain(|(t, ..)| *t != me);
}

/// The requests this thread sent while `f` ran.
fn sent(f: impl FnOnce()) -> Vec<(Request, Option<String>)> {
    let me = std::thread::current().id();
    forget();
    f();
    let mut all = seen().lock().unwrap();
    let mine = all
        .iter()
        .filter(|(t, ..)| *t == me)
        .map(|(_, r, s)| (r.clone(), s.clone()))
        .collect();
    all.retain(|(t, ..)| *t != me);
    mine
}

const ROWS: &str = "1,apple,2026-01-01;2,pear,2026-02-01;3,plum,~;4,~,2026-04-01";

fn setup(s: &mut Session) {
    s.execute(&format!(
        "CREATE SERVER mem FOREIGN DATA WRAPPER memory OPTIONS (columns 'id int, name text, d date', rows '{ROWS}')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE fruit SERVER mem").unwrap();
}

#[test]
fn a_foreign_table_reads_its_source() {
    let mut s = session();
    setup(&mut s);
    assert_eq!(
        rows(&mut s, "SELECT id, name, d FROM fruit ORDER BY id"),
        vec![
            vec!["1", "apple", "2026-01-01"],
            vec!["2", "pear", "2026-02-01"],
            vec!["3", "plum", "NULL"],
            vec!["4", "NULL", "2026-04-01"],
        ]
    );
    // Joined with a table of its own.
    s.execute("CREATE TABLE price (id INT, p INT)").unwrap();
    s.execute("INSERT INTO price VALUES (1, 10), (3, 30)")
        .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT f.name, p.p FROM fruit f JOIN price p ON p.id = f.id ORDER BY 1"
        ),
        vec![vec!["apple", "10"], vec!["plum", "30"]]
    );
    // Declared columns: the connector's values cast to them.
    s.execute("CREATE FOREIGN TABLE f2 (id int NOT NULL, name text) SERVER mem")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT sum(id) FROM f2"), vec![vec!["10"]]);
}

#[test]
fn conditions_are_sent_as_the_connector_bids() {
    let mut s = session();
    setup(&mut s);
    let mut got = Vec::new();
    let requests = sent(|| {
        got = rows(
            &mut s,
            "SELECT id FROM fruit WHERE id = 2 AND name LIKE 'p%' AND d > '2026-01-15'",
        );
    });
    assert_eq!(got, vec![vec!["2"]]);
    let (req, _) = &requests[0];
    // `=` exact, `>` inexact (sent and checked again), LIKE not sent.
    assert_eq!(req.conjuncts.len(), 2, "{req:?}");
    assert!(matches!(
        req.conjuncts[0],
        Conjunct::Compare {
            op: Op::Eq,
            column: 0,
            ..
        }
    ));
    assert!(matches!(
        req.conjuncts[1],
        Conjunct::Compare {
            op: Op::Gt,
            column: 2,
            ..
        }
    ));
    // Every column is read (`None`).
    assert_eq!(req.columns, None);
    let p = plan(
        &mut s,
        "SELECT id FROM fruit WHERE id = 2 AND name LIKE 'p%' AND d > '2026-01-15'",
    );
    assert!(p.contains("Foreign Scan on fruit using memory"), "{p}");
    assert!(p.contains("Sent: id = 2 AND d > 2026-01-15"), "{p}");
    assert!(p.contains("Filter:"), "{p}");

    // A constant on the left, IN, IS NULL.
    let requests = sent(|| {
        got = rows(
            &mut s,
            "SELECT id FROM fruit WHERE 3 = id OR id = 4 ORDER BY id",
        );
    });
    assert_eq!(got, vec![vec!["3"], vec!["4"]]);
    assert!(requests[0].0.conjuncts.is_empty(), "an OR is checked here");
    let requests = sent(|| {
        got = rows(
            &mut s,
            "SELECT id FROM fruit WHERE id IN (1, 4) AND name IS NULL",
        );
    });
    assert_eq!(got, vec![vec!["4"]]);
    assert_eq!(requests[0].0.conjuncts.len(), 2);
    // Only the columns read.
    let requests = sent(|| {
        got = rows(&mut s, "SELECT name FROM fruit WHERE name = 'pear'");
    });
    assert_eq!(got, vec![vec!["pear"]]);
    assert_eq!(requests[0].0.columns.as_deref(), Some(&[1][..]));
}

#[test]
fn a_limit_is_sent_only_when_every_condition_was_exact() {
    let mut s = session();
    setup(&mut s);
    let mut got = Vec::new();
    let requests = sent(|| got = rows(&mut s, "SELECT id FROM fruit LIMIT 2 OFFSET 1"));
    assert_eq!(got.len(), 2);
    assert_eq!(requests[0].0.limit, Some(3));
    let requests = sent(|| got = rows(&mut s, "SELECT id FROM fruit WHERE id = 1 LIMIT 5"));
    assert_eq!(got, vec![vec!["1"]]);
    assert_eq!(requests[0].0.limit, Some(5));
    // A condition checked here: no limit sent (it would cut rows short).
    let requests = sent(|| got = rows(&mut s, "SELECT id FROM fruit WHERE name LIKE 'p%' LIMIT 1"));
    assert_eq!(got, vec![vec!["2"]]);
    assert_eq!(requests[0].0.limit, None);
    let requests = sent(|| {
        got = rows(
            &mut s,
            "SELECT id FROM fruit WHERE d > '2026-01-15' LIMIT 1",
        )
    });
    assert_eq!(got.len(), 1);
    assert_eq!(requests[0].0.limit, None);
    // An ORDER BY between: not sent.
    let requests = sent(|| got = rows(&mut s, "SELECT id FROM fruit ORDER BY id DESC LIMIT 1"));
    assert_eq!(got, vec![vec!["4"]]);
    assert_eq!(requests[0].0.limit, None);
}

#[test]
fn files_are_read_by_name() {
    let mut s = session();
    let cols = "columns => 'id int, name text'";
    let got = rows(
        &mut s,
        &format!(
            "SELECT name FROM read_memory('/data/x.mem', {cols}, rows => '1,a;2,b') WHERE id = 2"
        ),
    );
    assert_eq!(got, vec![vec!["b"]]);
    // By its extension; named by the file.
    s.execute(&format!(
        "CREATE TABLE opts AS SELECT * FROM read_memory('/data/y.mem', {cols}, rows => '5,e')"
    ))
    .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id, name FROM opts"),
        vec![vec!["5", "e"]]
    );
    let e = err(&mut s, "SELECT * FROM '/data/z.mem'");
    assert!(e.message.contains("option columns is required"), "{e}");
    let e = err(&mut s, "SELECT * FROM '/data/z.unknown'");
    assert_eq!(e.code, "42704", "{e}");
    let e = err(
        &mut s,
        "SELECT * FROM read_memory('/data/z.mem', bad => 'x', columns => 'a int')",
    );
    assert_eq!(e.code, "22023", "{e}");
}

#[test]
fn the_catalog_objects_are_made_altered_and_dropped() {
    let mut s = session();
    setup(&mut s);
    // Twice: an error, or nothing with IF NOT EXISTS.
    assert_eq!(
        err(&mut s, "CREATE SERVER mem FOREIGN DATA WRAPPER memory").code,
        "42710"
    );
    s.execute("CREATE SERVER IF NOT EXISTS mem FOREIGN DATA WRAPPER memory")
        .unwrap();
    assert_eq!(
        err(&mut s, "CREATE SERVER x FOREIGN DATA WRAPPER nothing").code,
        "42704"
    );
    assert_eq!(
        err(
            &mut s,
            "CREATE SERVER x FOREIGN DATA WRAPPER memory OPTIONS (bad 'y')"
        )
        .code,
        "22023"
    );
    // A credential as text is refused; a secret is named instead.
    let e = err(
        &mut s,
        "CREATE USER MAPPING FOR public SERVER mem OPTIONS (password 'hunter2')",
    );
    assert_eq!(e.code, "22023");
    assert!(e.hint.as_deref().unwrap_or("").contains("secret"), "{e:?}");
    nucleus_sql::secrets::set_keyring(Some(Arc::new(nucleus_sql::secrets::StaticKey([7; 32]))));
    s.execute("CREATE SECRET pw VALUE 'hunter2'").unwrap();
    s.execute("CREATE USER MAPPING FOR public SERVER mem OPTIONS (user 'reader', secret 'pw')")
        .unwrap();
    let requests = sent(|| {
        rows(&mut s, "SELECT count(*) FROM fruit");
    });
    assert_eq!(requests[0].1.as_deref(), Some("hunter2"));
    // The catalog's views (what MCP lists); a mapping's secret by name.
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, wrapper, server, columns FROM nc_catalog.foreign_tables"
        ),
        vec![vec!["fruit", "memory", "mem", "3"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, type FROM nc_catalog.foreign_columns WHERE table_name = 'fruit' ORDER BY position"
        ),
        vec![
            vec!["id", "bigint"],
            vec!["name", "text"],
            vec!["d", "date"]
        ]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT server, role, options FROM nc_catalog.user_mappings"
        ),
        vec![vec!["mem", "public", "{user=reader,secret=pw}"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, wrapper FROM nc_catalog.foreign_servers"
        ),
        vec![vec!["mem", "memory"]]
    );
    // A name taken by a table.
    s.execute("CREATE TABLE plain (a INT)").unwrap();
    assert_eq!(
        err(&mut s, "CREATE FOREIGN TABLE plain SERVER mem").code,
        "42P07"
    );
    // ALTER SERVER: the next read uses the new options.
    s.execute("ALTER SERVER mem OPTIONS (SET rows '9,z,~')")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id, name FROM fruit"),
        vec![vec!["9", "z"]]
    );
    assert_eq!(
        err(&mut s, "ALTER SERVER mem OPTIONS (DROP nothing)").code,
        "42704"
    );
    // The server's foreign tables keep it.
    assert_eq!(err(&mut s, "DROP SERVER mem").code, "2BP01");
    s.execute("DROP FOREIGN TABLE fruit").unwrap();
    assert_eq!(err(&mut s, "SELECT * FROM fruit").code, "42P01");
    s.execute("DROP SERVER mem CASCADE").unwrap();
    s.execute("DROP SERVER IF EXISTS mem").unwrap();
    s.execute("DROP USER MAPPING IF EXISTS FOR public SERVER mem")
        .unwrap();
}

#[test]
fn import_foreign_schema_makes_a_table_for_each() {
    let mut s = session();
    s.execute(
        "CREATE SERVER mem FOREIGN DATA WRAPPER memory OPTIONS (columns 'id int', rows '1;2')",
    )
    .unwrap();
    s.execute("IMPORT FOREIGN SCHEMA sales EXCEPT (notes) FROM SERVER mem INTO public")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM orders"), vec![vec!["2"]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM lines"), vec![vec!["2"]]);
    assert_eq!(err(&mut s, "SELECT * FROM notes").code, "42P01");
    s.execute("IMPORT FOREIGN SCHEMA sales LIMIT TO (notes) FROM SERVER mem INTO public")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM notes"), vec![vec!["2"]]);
    // Again: the tables are there.
    assert_eq!(
        err(
            &mut s,
            "IMPORT FOREIGN SCHEMA sales LIMIT TO (notes) FROM SERVER mem INTO public"
        )
        .code,
        "42P07"
    );
}

#[test]
fn attached_schemas_are_read_by_name() {
    let mut s = session();
    s.execute(
        "CREATE SERVER mem FOREIGN DATA WRAPPER memory OPTIONS (columns 'id int, name text', rows '1,a;2,b;3,c')",
    )
    .unwrap();
    s.execute("ATTACH SERVER mem AS shop OPTIONS (schema 'sales')")
        .unwrap();
    // Its tables by name: nothing imported, the columns asked.
    assert_eq!(
        rows(
            &mut s,
            "SELECT name FROM shop.orders WHERE id > 1 ORDER BY id"
        ),
        vec![vec!["b"], vec!["c"]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM shop.lines l JOIN shop.notes n ON l.id = n.id"
        ),
        vec![vec!["3"]]
    );
    assert_eq!(err(&mut s, "SELECT * FROM orders").code, "42P01");
    let e = err(&mut s, "SELECT * FROM shop.nothing");
    assert_eq!(e.code, "42P01", "{e}");
    assert!(e.hint.unwrap_or_default().contains("schema sales"));
    // The remote table's options reach the connector (its name there).
    let explain = rows(&mut s, "EXPLAIN SELECT * FROM shop.orders")
        .into_iter()
        .map(|r| r.join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(explain.contains("shop.orders"), "{explain}");
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, server, schema, options FROM nc_catalog.attached"
        ),
        vec![vec!["shop", "mem", "sales", "{schema=sales}"]]
    );
    // Names nucleus keeps; one taken; the server's dependents.
    assert_eq!(err(&mut s, "ATTACH SERVER mem AS public").code, "3F000");
    assert_eq!(err(&mut s, "ATTACH SERVER mem AS shop").code, "42710");
    s.execute("ATTACH IF NOT EXISTS SERVER mem AS shop")
        .unwrap();
    assert_eq!(err(&mut s, "ATTACH SERVER none AS x").code, "42704");
    assert_eq!(err(&mut s, "DROP SERVER mem").code, "2BP01");
    // Another role: the server's USAGE to attach and to read.
    s.execute("CREATE ROLE bob LOGIN").unwrap();
    s.execute("SET ROLE bob").unwrap();
    assert_eq!(err(&mut s, "SELECT * FROM shop.orders").code, "42501");
    assert_eq!(err(&mut s, "ATTACH SERVER mem AS mine").code, "42501");
    assert_eq!(err(&mut s, "DETACH shop").code, "42501");
    s.execute("RESET ROLE").unwrap();
    s.execute("GRANT USAGE ON FOREIGN SERVER mem TO bob")
        .unwrap();
    s.execute("SET ROLE bob").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM shop.orders"),
        vec![vec!["3"]]
    );
    s.execute("RESET ROLE").unwrap();
    // Only read (gh #77): said so, not "does not exist"; the connector
    // here writes nowhere, so nothing else is advised, nor promised.
    for q in [
        "INSERT INTO shop.orders VALUES (4, 'd')",
        "UPDATE shop.orders SET name = 'x'",
        "DELETE FROM shop.orders",
        "WITH d AS (SELECT 1) DELETE FROM shop.orders",
        "MERGE INTO shop.orders o USING shop.lines l ON o.id = l.id WHEN MATCHED THEN DELETE",
        "PREPARE p AS INSERT INTO shop.orders VALUES ($1, 'd'); EXECUTE p(1)",
    ] {
        let e = err(&mut s, q);
        assert_eq!(e.code, "0A000", "{q}: {e}");
        assert!(e.message.contains("only read"), "{q}: {e}");
        assert!(e.hint.unwrap_or_default().contains("write it there"));
    }
    let e = err(&mut s, "INSERT INTO shop.nothing VALUES (1)");
    assert_eq!(e.code, "42P01", "{e}");
    assert!(e.hint.unwrap_or_default().contains("schema sales"));
    for (writable, code) in [("true", "0A000"), ("perhaps", "22023")] {
        let sql = format!("ATTACH SERVER mem AS w OPTIONS (writable '{writable}')");
        assert_eq!(err(&mut s, &sql).code, code, "{writable}");
    }
    // Detached: gone; the server free to go.
    s.execute("DETACH shop").unwrap();
    assert_eq!(err(&mut s, "SELECT * FROM shop.orders").code, "42P01");
    assert_eq!(err(&mut s, "DETACH shop").code, "42704");
    s.execute("DETACH IF EXISTS shop").unwrap();
    s.execute("ATTACH SERVER mem AS again").unwrap();
    s.execute("DROP SERVER mem CASCADE").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM nc_catalog.attached"),
        vec![vec!["0"]]
    );
}

#[test]
fn many_keys_go_as_a_bloom_filter_and_reads_are_timed() {
    let mut s = session();
    // 6000 remote rows; 3000 local keys, every other one of them there.
    let remote: Vec<String> = (1..=6000).map(|i| format!("{i},n{i}")).collect();
    s.execute(&format!(
        "CREATE SERVER slow FOREIGN DATA WRAPPER memory OPTIONS (columns 'id int, name text', rows '{}', delay_ms '20')",
        remote.join(";")
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE far (id int, name text) SERVER slow")
        .unwrap();
    s.execute("CREATE TABLE near (k int)").unwrap();
    s.execute("INSERT INTO near SELECT g * 4 FROM generate_series(1, 3000) g")
        .unwrap();
    forget();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*), sum(f.id) FROM near n JOIN far f ON f.id = n.k"
        ),
        vec![vec!["1500", "4503000"]]
    );
    // Sent: the keys' range and a filter of the 3000 (not an IN of them).
    // (Other tests read at the same time: this one's read by its keys.)
    let sent = seen().lock().unwrap().clone();
    let (filter, req) = sent
        .iter()
        .find_map(|(_, r, _)| {
            r.conjuncts.iter().find_map(|c| match c {
                Conjunct::Bloom { filter, .. } if filter.keys() == 3000 => {
                    Some((filter.clone(), r.clone()))
                }
                _ => None,
            })
        })
        .expect("a read sent a filter of the 3000 keys");
    assert_eq!(filter.keys(), 3000);
    assert!(filter.bytes().len() <= 3000 * 2, "{}", filter.bytes().len());
    assert!(
        req.conjuncts
            .iter()
            .any(|c| matches!(c, Conjunct::Compare { op: Op::Ge, .. }))
    );
    // Every key passes; few others (about 0.5 %).
    for k in 1..=3000 {
        assert!(filter.may_contain(&Value::Int(k * 4)));
    }
    let others = (1..=20_000)
        .filter(|i| i % 4 != 0 && filter.may_contain(&Value::Int(*i)))
        .count();
    assert!(others < 300, "{others} of 15000 others pass");
    // Another type's value is cast before it is tested.
    assert!(filter.may_contain(&Value::Text("8".into())));
    // A few keys go as IN still.
    s.execute("CREATE TABLE few (k int)").unwrap();
    s.execute("INSERT INTO few VALUES (2), (3), (5)").unwrap();
    forget();
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM few JOIN far f ON f.id = few.k"
        ),
        vec![vec!["3"]]
    );
    let sent = seen().lock().unwrap().clone();
    let few = sent
        .iter()
        .find(|(_, r, _)| {
            r.conjuncts
                .iter()
                .any(|c| matches!(c, Conjunct::In { values, .. } if values.len() == 3))
        })
        .expect("the three keys sent as IN");
    assert!(
        few.1
            .conjuncts
            .iter()
            .all(|c| !matches!(c, Conjunct::Bloom { .. })),
        "{:?}",
        few.1.conjuncts
    );
    // Its reads were timed: until the first row the delay at least.
    let costs = rows(
        &mut s,
        "SELECT reads, startup_ms >= 20, row_us IS NOT NULL FROM nc_catalog.foreign_costs WHERE source = 'server slow'",
    );
    assert_eq!(costs.len(), 1, "{costs:?}");
    assert!(costs[0][0].parse::<i64>().unwrap() >= 2, "{costs:?}");
    assert_eq!(costs[0][1], "t", "{costs:?}");
    s.execute("CREATE TABLE mid (id int PRIMARY KEY, g int)")
        .unwrap();
    s.execute("INSERT INTO mid SELECT g, g % 10 FROM generate_series(1, 20000) g")
        .unwrap();
    s.execute("ANALYZE").unwrap();
    // The slow source (its startup and rows measured) is joined last, to
    // the local rows that join: bound to their keys.
    for (q, want) in [
        (
            "SELECT count(*) FROM far f JOIN mid m ON m.id = f.id JOIN few ON few.k = m.id",
            "3",
        ),
        (
            "SELECT count(*) FROM far f JOIN mid m ON m.id = f.id WHERE m.g = 3",
            "600",
        ),
    ] {
        let plan = rows(&mut s, &format!("EXPLAIN {q}")).concat().join("\n");
        assert!(
            plan.lines()
                .rev()
                .nth(1)
                .unwrap()
                .contains("Foreign Scan on far"),
            "{plan}"
        );
        assert_eq!(rows(&mut s, q), vec![vec![want]]);
    }
    // bloom_contains: where a filter is sent (another nucleus) it is
    // tested so.
    let zeros = "00".repeat(32);
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT bloom_contains('\\x{zeros}'::bytea, 1)")
        ),
        vec![vec!["f"]]
    );
    assert_eq!(
        err(&mut s, "SELECT bloom_contains('\\x00'::bytea, 1)").code,
        "22023"
    );
}

#[test]
fn what_a_role_may_read() {
    let mut s = session();
    setup(&mut s);
    s.execute("CREATE ROLE alice LOGIN").unwrap();
    s.execute("GRANT CREATE ON SCHEMA public TO alice").unwrap();
    s.execute("SET ROLE alice").unwrap();
    // No SELECT on the foreign table.
    assert_eq!(err(&mut s, "SELECT * FROM fruit").code, "42501");
    // No USAGE on the server.
    assert_eq!(
        err(&mut s, "CREATE FOREIGN TABLE mine SERVER mem").code,
        "42501"
    );
    // A file is read only under external_roots, a URL under external_urls.
    let e = err(
        &mut s,
        "SELECT * FROM read_memory('/data/a.mem', columns => 'id int', rows => '1')",
    );
    assert_eq!(e.code, "42501");
    assert!(e.message.contains("external_roots"), "{e}");
    s.execute("RESET ROLE").unwrap();
    s.execute("GRANT SELECT ON fruit TO alice").unwrap();
    s.execute("GRANT USAGE ON FOREIGN SERVER mem TO alice")
        .unwrap();
    s.execute("ALTER DATABASE nucleus SET external_roots = '/data'")
        .unwrap();
    s.execute("ALTER DATABASE nucleus SET external_urls = 'https://data.example.com/open'")
        .unwrap();
    s.execute("SET ROLE alice").unwrap();
    assert_eq!(rows(&mut s, "SELECT count(*) FROM fruit"), vec![vec!["4"]]);
    s.execute("CREATE FOREIGN TABLE mine SERVER mem").unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT * FROM read_memory('/data/a.mem', columns => 'id int', rows => '1')"
        ),
        vec![vec!["1"]]
    );
    // Not through `..`, not a sibling directory.
    for path in ["/data/../etc/a.mem", "/database/a.mem"] {
        let e = err(
            &mut s,
            &format!("SELECT * FROM read_memory('{path}', columns => 'id int', rows => '1')"),
        );
        assert_eq!(e.code, "42501", "{path}");
    }
    // A URL: under the prefix only.
    let ok = "SELECT * FROM read_memory('/data/a.mem', url => 'https://DATA.example.com/open/x', columns => 'id int', rows => '1')";
    assert_eq!(rows(&mut s, ok), vec![vec!["1"]]);
    let e = err(
        &mut s,
        "SELECT * FROM read_memory('/data/a.mem', url => 'https://data.example.com/openx', columns => 'id int', rows => '1')",
    );
    assert_eq!(e.code, "42501");
    // A server alice owns not; its mapping for her she may make.
    assert_eq!(
        err(&mut s, "CREATE USER MAPPING FOR public SERVER mem").code,
        "42501"
    );
    s.execute("CREATE USER MAPPING FOR CURRENT_USER SERVER mem")
        .unwrap();
    assert_eq!(err(&mut s, "DROP SERVER mem CASCADE").code, "42501");
    s.execute("RESET ROLE").unwrap();
    // What alice owns keeps her.
    assert_eq!(err(&mut s, "DROP ROLE alice").code, "2BP01");
}

#[test]
fn a_top_n_is_sent_when_the_connector_sorts() {
    let mut s = session();
    s.execute(&format!(
        "CREATE SERVER sorted FOREIGN DATA WRAPPER memory OPTIONS (columns 'id int, name text, d date', rows '{ROWS}', sorts 'yes')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE ranked SERVER sorted")
        .unwrap();
    setup(&mut s);
    let q = "SELECT id, name FROM ranked ORDER BY name DESC NULLS LAST LIMIT 2 OFFSET 1";
    let p = plan(&mut s, q);
    assert!(
        p.contains("Order Sent: name DESC NULLS LAST Limit Sent: 3"),
        "{p}"
    );
    let requests = sent(|| {
        let mut want = rows(
            &mut s,
            "SELECT id, name FROM fruit ORDER BY name DESC NULLS LAST LIMIT 2 OFFSET 1",
        );
        assert_eq!(rows(&mut s, q), std::mem::take(&mut want));
    });
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].0.limit, Some(3));
    assert_eq!(requests[1].0.order.len(), 1);
    // The connector that does not sort: everything read, sorted here.
    assert!(requests[0].0.order.is_empty() && requests[0].0.limit.is_none());
    // An expression it is not offered; a filter kept here: no top-n.
    let p = plan(&mut s, "SELECT id FROM ranked ORDER BY id + 1 LIMIT 2");
    assert!(!p.contains("Order Sent"), "{p}");
    let p = plan(
        &mut s,
        "SELECT id FROM ranked WHERE id > 1 ORDER BY id LIMIT 2",
    );
    assert!(!p.contains("Order Sent"), "{p}");
    // Two keys, by position.
    let p = plan(&mut s, "SELECT name, id FROM ranked ORDER BY 2, 1 LIMIT 2");
    assert!(p.contains("Order Sent: id, name Limit Sent: 2"), "{p}");
}

#[test]
fn a_join_sends_its_keys_to_the_foreign_side() {
    let mut s = session();
    setup(&mut s);
    s.execute("CREATE TABLE vip (name text)").unwrap();
    s.execute("INSERT INTO vip VALUES ('pear'), ('plum'), ('pear')")
        .unwrap();
    let want = vec![vec!["pear", "2"], vec!["plum", "3"]];
    // A bind join: the local side read first, its keys sent.
    for q in [
        "SELECT v.name, f.id FROM vip v JOIN fruit f ON v.name = f.name GROUP BY 1, 2 ORDER BY 1",
        // A dynamic filter: the foreign side probes, the local keys sent.
        "SELECT f.name, f.id FROM fruit f JOIN vip v ON v.name = f.name GROUP BY 1, 2 ORDER BY 1",
        "SELECT name, id FROM fruit WHERE name IN (SELECT name FROM vip) ORDER BY 1",
    ] {
        let requests = sent(|| assert_eq!(rows(&mut s, q), want, "{q}"));
        assert_eq!(requests.len(), 1, "{q}");
        assert_eq!(
            requests[0].0.conjuncts,
            vec![Conjunct::In {
                column: 1,
                values: vec![Value::Text("pear".into()), Value::Text("plum".into())],
            }],
            "{q}"
        );
    }
    // A left join keeps every left row; its right side may be bound.
    let requests = sent(|| {
        assert_eq!(
            rows(
                &mut s,
                "SELECT count(*) FROM vip v LEFT JOIN fruit f ON v.name = f.name"
            ),
            vec![vec!["3"]]
        );
    });
    assert_eq!(requests[0].0.conjuncts.len(), 1);
    // A left join that keeps the foreign rows: nothing bound.
    let requests = sent(|| {
        assert_eq!(
            rows(
                &mut s,
                "SELECT count(*) FROM fruit f LEFT JOIN vip v ON v.name = f.name"
            ),
            vec![vec!["5"]]
        );
    });
    assert!(requests[0].0.conjuncts.is_empty());
    // No key on the local side: an empty IN, no row read.
    s.execute("DELETE FROM vip").unwrap();
    let requests = sent(|| {
        assert_eq!(
            rows(
                &mut s,
                "SELECT count(*) FROM vip v JOIN fruit f ON v.name = f.name"
            ),
            vec![vec!["0"]]
        );
    });
    assert_eq!(
        requests[0].0.conjuncts,
        vec![Conjunct::In {
            column: 1,
            values: vec![]
        }]
    );
    // More keys than a list takes: their range, and a Bloom filter of
    // them (§M24.5 Y9).
    s.execute("CREATE TABLE many (id int)").unwrap();
    s.execute("INSERT INTO many SELECT g FROM generate_series(2, 1502) g")
        .unwrap();
    let requests = sent(|| {
        assert_eq!(
            rows(
                &mut s,
                "SELECT count(*) FROM many m JOIN fruit f ON m.id = f.id"
            ),
            vec![vec!["3"]]
        );
    });
    assert_eq!(requests[0].0.conjuncts.len(), 3, "{:?}", requests[0].0);
}

/// A connector that reads columns gives the rows one that reads rows
/// does — on one thread and on several, its conditions sent or checked,
/// joined with a local table (its keys sent) — through the vectorized
/// executor.
#[test]
fn a_source_read_as_columns_reads_as_rows() {
    let mut s = session();
    setup(&mut s);
    let many: Vec<String> = (1..=40)
        .map(|i| {
            format!(
                "{i},{},{}",
                if i % 5 == 0 {
                    "~".into()
                } else {
                    format!("n{}", i % 6)
                },
                if i % 7 == 0 {
                    "~".into()
                } else {
                    format!("2026-01-{:02}", 1 + i % 28)
                }
            )
        })
        .collect();
    let many = many.join(";");
    for (server, wrapper) in [("m2", "memory"), ("c2", "columnar")] {
        s.execute(&format!(
            "CREATE SERVER {server} FOREIGN DATA WRAPPER {wrapper} OPTIONS (columns 'id int, name text, d date', rows '{many}')"
        ))
        .unwrap();
    }
    s.execute("CREATE FOREIGN TABLE rm SERVER m2").unwrap();
    s.execute("CREATE FOREIGN TABLE rc SERVER c2").unwrap();
    s.execute("CREATE TABLE vip (name text)").unwrap();
    s.execute("INSERT INTO vip VALUES ('n1'), ('n4')").unwrap();
    let queries = [
        "SELECT * FROM {t} ORDER BY id",
        "SELECT count(*), sum(id), min(d), max(d), count(name) FROM {t}",
        "SELECT name, count(*), min(id) FROM {t} GROUP BY name ORDER BY name",
        "SELECT id FROM {t} WHERE name = 'n2' ORDER BY id",
        "SELECT id FROM {t} WHERE name IN ('n1', 'n3') AND id > 10 ORDER BY id",
        "SELECT id, d FROM {t} WHERE d >= '2026-01-20' ORDER BY id",
        "SELECT count(*) FROM {t} WHERE name IS NULL",
        "SELECT count(DISTINCT name) FROM {t}",
        "SELECT v.name, count(*) FROM vip v JOIN {t} f ON v.name = f.name GROUP BY 1 ORDER BY 1",
        "SELECT f.id FROM {t} f WHERE f.name IN (SELECT name FROM vip) ORDER BY 1",
    ];
    // (WASI has no threads: one worker there.)
    let workers: &[&str] = if cfg!(target_os = "wasi") {
        &["1"]
    } else {
        &["1", "4"]
    };
    for &workers in workers {
        s.execute(&format!("SET parallel_workers = {workers}"))
            .unwrap();
        for q in queries {
            let by_rows = rows(&mut s, &q.replace("{t}", "rm"));
            columnar_reads().lock().unwrap().clear();
            let by_columns = rows(&mut s, &q.replace("{t}", "rc"));
            assert_eq!(by_columns, by_rows, "{q}, {workers} workers");
            assert!(!by_rows.is_empty(), "{q}");
            // (Rows that become rows on one thread, nothing checked
            // here, gain nothing from batches: read as rows.)
            if workers == "4" || (q.contains("count") && !q.contains("JOIN")) {
                assert!(
                    !columnar_reads().lock().unwrap().is_empty(),
                    "{q}: not read as columns"
                );
            }
        }
    }
    // The join's keys were sent to the columns' read too (on 4 workers:
    // on one, the join's side is read as rows — WASI's case).
    columnar_reads().lock().unwrap().clear();
    rows(
        &mut s,
        "SELECT v.name, f.id FROM vip v JOIN rc f ON v.name = f.name",
    );
    let reads = columnar_reads().lock().unwrap().clone();
    assert!(
        cfg!(target_os = "wasi")
            || reads.iter().any(|r| r.conjuncts
                == vec![Conjunct::In {
                    column: 1,
                    values: vec![Value::Text("n1".into()), Value::Text("n4".into())],
                }]),
        "{reads:?}"
    );
    // Under a limit sent, the rows are read as rows.
    columnar_reads().lock().unwrap().clear();
    assert_eq!(
        rows(&mut s, "SELECT id FROM rc WHERE name = 'n1' LIMIT 2").len(),
        2
    );
}

/// A stored function reads another system and writes none: refused as it
/// is made, and, its body unseen then, as it runs (PLAN.md §M30 A8).
#[test]
fn a_function_reads_other_systems_only() {
    let mut s = session();
    setup(&mut s);
    s.execute(
        "CREATE FUNCTION fruits() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM fruit'",
    )
    .unwrap();
    assert_eq!(rows(&mut s, "SELECT fruits()"), vec![vec!["4"]]);
    let refused = |s: &mut Session, sql: &str| {
        let e = s.execute(sql).unwrap_err();
        assert_eq!(e.code, "0A000", "{sql}: {}", e.message);
        assert!(e.message.contains("may only read"), "{}", e.message);
    };
    for write in [
        "INSERT INTO fruit VALUES (9, ''fig'')",
        "UPDATE fruit SET name = ''fig'' WHERE id = 1",
        "DELETE FROM fruit",
    ] {
        s.execute("SET check_function_bodies = on").unwrap();
        let body = format!("LANGUAGE sql AS '{write}'");
        refused(
            &mut s,
            &format!("CREATE OR REPLACE FUNCTION w() RETURNS void {body}"),
        );
        refused(&mut s, &format!("CREATE OR REPLACE PROCEDURE p() {body}"));
        s.execute("SET check_function_bodies = off").unwrap();
        s.execute(&format!(
            "CREATE OR REPLACE FUNCTION w() RETURNS void {body};
             CREATE OR REPLACE PROCEDURE p() {body};
             CREATE OR REPLACE FUNCTION through() RETURNS void LANGUAGE sql AS 'SELECT w()'"
        ))
        .unwrap();
        for call in ["SELECT w()", "CALL p()", "SELECT through()"] {
            refused(&mut s, call);
        }
        // In PL/pgSQL too, and by a text it makes as it runs.
        s.execute("SET check_function_bodies = on").unwrap();
        let write = write.replace("''", "'");
        for body in [
            format!("{write};"),
            format!("BEGIN {write}; EXCEPTION WHEN division_by_zero THEN NULL; END;"),
            format!("EXECUTE $x${write}$x$;"),
        ] {
            refused(&mut s, &format!("DO $$ BEGIN {body} END $$"));
        }
        refused(
            &mut s,
            &format!(
                "CREATE OR REPLACE FUNCTION w2() RETURNS void LANGUAGE plpgsql AS
                 $$ BEGIN IF false THEN {write}; END IF; END $$"
            ),
        );
    }
}

/// `REACH`: how far a routine may read, the shortest of its own, its
/// callers' and the database's (PLAN.md §M30 A8 F2).
#[test]
fn how_far_a_function_reads() {
    let mut s = session();
    setup(&mut s);
    s.execute(
        "CREATE VIEW seen AS SELECT * FROM fruit;
         CREATE FUNCTION far() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM fruit';
         CREATE FUNCTION viewed() RETURNS bigint LANGUAGE sql REACH server AS 'SELECT count(*) FROM seen';
         CREATE FUNCTION near() RETURNS bigint LANGUAGE sql REACH database AS 'SELECT far()';
         CREATE FUNCTION nearer() RETURNS bigint LANGUAGE sql REACH remote AS 'SELECT near()'",
    )
    .unwrap();
    // (Asked first where it may, its plan kept.)
    for _ in 0..3 {
        assert_eq!(rows(&mut s, "SELECT far()"), vec![vec!["4"]]);
    }
    for call in ["SELECT near()", "SELECT nearer()", "SELECT viewed()"] {
        let e = s.execute(call).unwrap_err();
        assert_eq!(e.code, "2F004", "{call}: {}", e.message);
    }
    assert_eq!(rows(&mut s, "SELECT far()"), vec![vec!["4"]]);
    s.execute("ALTER DATABASE nucleus SET routine_reach = 'database'")
        .unwrap();
    let e = s.execute("SELECT far()").unwrap_err();
    assert_eq!(e.code, "2F004", "{}", e.message);
    // The statement itself reads what it may.
    assert_eq!(rows(&mut s, "SELECT count(*) FROM fruit"), vec![vec!["4"]]);
    s.execute("ALTER DATABASE nucleus RESET routine_reach")
        .unwrap();
    assert_eq!(rows(&mut s, "SELECT far()"), vec![vec!["4"]]);
    let shown = |s: &mut Session, sql: &str| rows(s, &format!("EXPLAIN {sql}")).concat();
    let last = |v: Vec<String>| v.last().cloned().unwrap_or_default();
    assert_eq!(last(shown(&mut s, "SELECT * FROM seen")), "Reach: remote");
    assert!(!last(shown(&mut s, "SELECT 1")).contains("Reach"));
}

/// What a system without transactions was sent stays there: so it is not
/// sent in a block, nor again when the statement meets a conflict here.
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
#[test]
fn a_write_beyond_recall_is_made_once() {
    use nucleus_sql::ext::foreign::Change;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    static SENT: AtomicUsize = AtomicUsize::new(0);
    static MEDDLE: AtomicBool = AtomicBool::new(false);
    struct Plain(Arc<dyn Kv>);
    impl Connector for Plain {
        fn name(&self) -> &str {
            "plain"
        }
        fn locations(&self, _: &Options) -> Vec<Location> {
            Vec::new()
        }
        fn columns(&self, _: &Context, _: &Options) -> Result<Vec<SourceColumn>> {
            columns_of(&Options(vec![("columns".into(), "n int".into())]))
        }
        fn scan(&self, _: &Context, _: &Options, _: &[SourceColumn], _: &Request) -> Result<Rows> {
            Ok(Box::new(std::iter::empty()))
        }
        fn modify(&self, cx: &Context, _: &Options, _: &[SourceColumn], _: &Change) -> Result<u64> {
            cx.beyond_recall("Plain")?;
            if MEDDLE.load(Relaxed) {
                // Another changes the row this statement has changed.
                let kv = Arc::clone(&self.0);
                std::thread::spawn(move || {
                    let mut s = Session::new(kv);
                    s.execute("UPDATE l SET n = n + 10").unwrap();
                })
                .join()
                .unwrap();
            }
            SENT.fetch_add(1, Relaxed);
            Ok(1)
        }
    }

    let kv: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(5)),
            Path::new("/once"),
            nucleus_kv::Options::default(),
        )
        .unwrap(),
    );
    let mut r = Registry::builtin();
    r.add_connector(Arc::new(Plain(Arc::clone(&kv)))).unwrap();
    let mut s = Session::with_registry(kv, Arc::new(r));
    s.execute(
        "CREATE SERVER p FOREIGN DATA WRAPPER plain; CREATE FOREIGN TABLE f (n int) SERVER p;
         CREATE TABLE l (n int); INSERT INTO l VALUES (1)",
    )
    .unwrap();
    let write = "WITH u AS (UPDATE l SET n = n + 1 RETURNING n) INSERT INTO f SELECT n FROM u";
    s.execute(write).unwrap();
    assert_eq!(SENT.load(Relaxed), 1);
    s.execute("BEGIN").unwrap();
    assert_eq!(err(&mut s, "INSERT INTO f VALUES (1)").code, "25001");
    s.execute("ROLLBACK").unwrap();
    assert_eq!(SENT.load(Relaxed), 1);
    MEDDLE.store(true, Relaxed);
    assert_eq!(err(&mut s, write).code, "40001");
    assert_eq!(SENT.load(Relaxed), 2);
    assert_eq!(rows(&mut s, "SELECT n FROM l"), [["12"]]);
}

/// What only the source could answer is refused, nothing asked of it: a
/// connector that computes nothing, and a live query (§M30).
#[test]
fn what_a_foreign_table_is_not_asked() {
    let mut s = session();
    setup(&mut s);
    let t = rows(&mut s, "SELECT name FROM nc_catalog.foreign_tables")[0][0].clone();
    let e = err(&mut s, &format!("SUBSCRIBE q AS SELECT * FROM {t}"));
    assert!(e.code == "0A000" && e.message.contains(&t), "{e}");
    let e = err(
        &mut s,
        &format!("SUBSCRIBE q AS SELECT 1 WHERE EXISTS (SELECT FROM {t})"),
    );
    assert_eq!(e.code, "0A000", "{e}");
    // An unclaimed database's administrator is no role of it, and maps
    // itself; and gives itself what is its own.
    s.execute(
        "CREATE SERVER own FOREIGN DATA WRAPPER memory;
         CREATE USER MAPPING FOR CURRENT_USER SERVER own",
    )
    .unwrap();
    s.execute(&format!("ALTER TABLE {t} OWNER TO CURRENT_USER"))
        .unwrap();
    s.execute(&format!(
        "CREATE ROLE ann; ALTER TABLE {t} OWNER TO ann; SET ROLE ann"
    ))
    .unwrap();
    s.execute(&format!("GRANT SELECT ON {t} TO PUBLIC"))
        .unwrap();
}
