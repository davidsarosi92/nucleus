// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Files as foreign tables through a nucleus session (PLAN.md §M24
//! X3–X5, X10): CSV, NDJSON, JSON and Parquet, local, compressed, by a
//! pattern and over HTTP; what is sent, what may be read.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::ext::Registry;
use nucleus_sql::{Output, Session};

fn session() -> Session {
    let mut r = Registry::builtin();
    nucleus_files::connect::register(&mut r).unwrap();
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    Session::with_registry(db, Arc::new(r))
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

fn one(s: &mut Session, sql: &str) -> String {
    rows(s, sql).remove(0).remove(0)
}

/// A directory of its own for a test's files, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("nucleus-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn file(&self, name: &str, data: &[u8]) -> String {
        let p = self.0.join(name);
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().replace('\\', "/")
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().replace('\\', "/")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
        .to_string_lossy()
        .replace('\\', "/")
}

/// A gzip member of `data` stored (DEFLATE's stored blocks), for a
/// `.gz` file without a compressor.
fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 255];
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(65535).collect()
    };
    for (i, c) in chunks.iter().enumerate() {
        out.push(u8::from(i + 1 == chunks.len()));
        out.extend_from_slice(&(c.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        out.extend_from_slice(c);
    }
    out.extend_from_slice(&nucleus_files::codec::deflate::crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

const CSV: &str = "id,name,price,day,ok\n1,apple,1.5,2026-01-01,true\n2,\"pear, green\",2,2026-01-02,false\n3,,,,\n4,\"say \"\"hi\"\"\",4.25,2026-01-04,true\n";

#[test]
fn csv_files_are_read_typed_and_filtered() {
    let mut s = session();
    let d = Dir::new("csv");
    let f = d.file("fruit.csv", CSV.as_bytes());
    // Types by the sample: arithmetic, dates and booleans work.
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id * 2, price * 2, day + 1, NOT ok FROM '{f}' WHERE id = 1")
        ),
        vec![vec!["2", "3", "2026-01-02", "f"]]
    );
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, name, price FROM '{f}' ORDER BY id")
        ),
        vec![
            vec!["1", "apple", "1.5"],
            vec!["2", "pear, green", "2"],
            vec!["3", "NULL", "NULL"],
            vec!["4", "say \"hi\"", "4.25"],
        ]
    );
    assert_eq!(
        one(&mut s, &format!("SELECT count(*) FROM '{f}' WHERE ok")),
        "2"
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT name FROM read_csv('{f}') WHERE day = '2026-01-02'")
        ),
        "pear, green"
    );
    // Exact: the plan checks nothing itself, and a limit is sent.
    let plan = rows(
        &mut s,
        &format!("EXPLAIN SELECT id FROM '{f}' WHERE id > 1 LIMIT 1"),
    )
    .concat()
    .join("\n");
    assert!(
        plan.contains("Sent: id > 1") && plan.contains("Limit Sent: 1"),
        "{plan}"
    );
    assert!(!plan.contains("Filter:"), "{plan}");
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT id FROM '{f}' WHERE id > 1 LIMIT 1")
        ),
        "2"
    );

    // A dialect: ';', no header, an alias's column names.
    let g = d.file("semi.txt", b"7;x\n8;y\n");
    assert_eq!(
        rows(
            &mut s,
            &format!(
                "SELECT a, b FROM read_csv('{g}', delimiter => ';', header => false) AS t (a, b) ORDER BY a"
            )
        ),
        vec![vec!["7", "x"], vec!["8", "y"]]
    );
    // A TSV.
    let t = d.file("t.tsv", b"k\tv\n1\tone\n");
    assert_eq!(one(&mut s, &format!("SELECT v FROM '{t}'")), "one");
    // A value its column's type does not take: the line named.
    let bad = d.file(
        "bad.csv",
        format!("n\n{}x\n", "1\n".repeat(1000)).as_bytes(),
    );
    let e = s
        .execute(&format!("SELECT sum(n) FROM '{bad}'"))
        .unwrap_err();
    assert!(e.message.contains("line 1002"), "{e}");
    // A foreign table over a server of the connector.
    s.execute("CREATE SERVER files FOREIGN DATA WRAPPER csv")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE fruit (id int, name text) SERVER files OPTIONS (location '{f}')"
    ))
    .unwrap();
    assert_eq!(
        one(
            &mut s,
            "SELECT string_agg(name, '|' ORDER BY id) FROM fruit"
        ),
        "apple|pear, green|say \"hi\""
    );
}

#[test]
fn patterns_and_compressed_files() {
    let mut s = session();
    let d = Dir::new("glob");
    d.file("part-1.csv", b"id,v\n1,a\n2,b\n");
    d.file("part-2.csv", b"v,id\nc,3\n");
    d.file("other.csv", b"id,v\n9,z\n");
    let pattern = format!("{}/part-*.csv", d.path());
    // Read in name order, columns by name.
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, v FROM '{pattern}' ORDER BY id")
        ),
        vec![vec!["1", "a"], vec!["2", "b"], vec!["3", "c"]]
    );
    let gz = d.file("big.csv.gz", &gzip(CSV.as_bytes()));
    assert_eq!(one(&mut s, &format!("SELECT count(*) FROM '{gz}'")), "4");
    let nd = d.file("e.ndjson.gz", &gzip(b"{\"a\":1}\n{\"a\":2}\n"));
    assert_eq!(one(&mut s, &format!("SELECT sum(a) FROM '{nd}'")), "3");
    let e = s
        .execute(&format!("SELECT * FROM '{}/none-*.csv'", d.path()))
        .unwrap_err();
    assert_eq!(e.code, "42704", "{e}");
}

#[test]
fn json_and_ndjson() {
    let mut s = session();
    let d = Dir::new("json");
    let nd = d.file(
        "events.ndjson",
        b"{\"id\": 1, \"kind\": \"click\", \"score\": 1.5, \"tags\": [\"a\"]}\n\n{\"id\": 2, \"kind\": \"view\", \"ok\": true}\n{\"id\": 3, \"kind\": \"click\", \"score\": 3}\n",
    );
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, kind, score, tags, ok FROM '{nd}' ORDER BY id")
        ),
        vec![
            vec!["1", "click", "1.5", "[\"a\"]", "NULL"],
            vec!["2", "view", "NULL", "NULL", "t"],
            vec!["3", "click", "3", "NULL", "NULL"],
        ]
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{nd}' WHERE kind = 'click'")
        ),
        "2"
    );
    // A document: its rows at a path.
    let doc = d.file(
        "api.json",
        br#"{"data": {"items": [{"n": 1}, {"n": 2}, {"n": 3}]}, "next": null}"#,
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT sum(n) FROM read_json('{doc}', path => 'data.items')")
        ),
        "6"
    );
    let bad = d.file("bad.ndjson", b"{\"a\": 1}\n{\"a\": \n");
    let e = s.execute(&format!("SELECT * FROM '{bad}'")).unwrap_err();
    assert!(e.message.contains("line 2"), "{e}");
}

#[test]
fn parquet_files_skip_what_their_statistics_rule_out() {
    let mut s = session();
    let f = fixture("parquet-testing/alltypes_plain.parquet");
    assert_eq!(one(&mut s, &format!("SELECT count(*) FROM '{f}'")), "8");
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, bool_col, int_col FROM '{f}' WHERE id IN (4, 7) ORDER BY id")
        ),
        vec![vec!["4", "t", "0"], vec!["7", "f", "1"]]
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{f}' WHERE id > 100")
        ),
        "0"
    );
    // A Bloom filter and statistics over a column of text.
    let b = fixture("parquet-testing/data_index_bloom_encoding_stats.parquet");
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{b}' WHERE \"String\" = 'Hello'")
        ),
        "1"
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{b}' WHERE \"String\" = 'not there'")
        ),
        "0"
    );
    // Every generated file reads whole.
    for name in [
        "types_v1_snappy",
        "types_v2_zstd_delta",
        "types_lz4_pages",
        "types_v2_gzip_split",
    ] {
        let g = fixture(&format!("generated/{name}.parquet"));
        let n: u64 = one(&mut s, &format!("SELECT count(*) FROM '{g}'"))
            .parse()
            .unwrap();
        assert!(n > 0, "{name}");
    }
    // A foreign table of a file pattern.
    let dir = fixture("generated");
    s.execute(&format!(
        "CREATE FOREIGN TABLE gen SERVER p OPTIONS (location '{dir}/types_v2_*.parquet')"
    ))
    .unwrap_err();
    s.execute("CREATE SERVER p FOREIGN DATA WRAPPER parquet")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE gen SERVER p OPTIONS (location '{dir}/types_v1_*.parquet')"
    ))
    .unwrap();
    assert!(
        one(&mut s, "SELECT count(*) FROM gen")
            .parse::<u64>()
            .unwrap()
            > 0
    );
}

/// `sql`'s rows read as columns (on one thread and on several) and as
/// rows (`batch_size` 0: the row-at-a-time executor, each connector's
/// `scan`) alike.
fn alike(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    s.execute("SET parallel_workers = 1").unwrap();
    let one_thread = rows(s, sql);
    s.execute("SET parallel_workers = 4").unwrap();
    let several = rows(s, sql);
    s.execute("SET batch_size = 0").unwrap();
    let by_rows = rows(s, sql);
    s.execute("RESET batch_size").unwrap();
    s.execute("RESET parallel_workers").unwrap();
    assert_eq!(one_thread, by_rows, "{sql}: one thread");
    assert_eq!(several, by_rows, "{sql}: several threads");
    by_rows
}

#[test]
fn columns_read_as_rows_are() {
    let mut s = session();
    // Parquet: every generated file, every column, and aggregates.
    for name in [
        "types_v1_snappy",
        "types_v2_zstd_delta",
        "types_lz4_pages",
        "types_v2_gzip_split",
        "types_v2_pages",
    ] {
        let g = fixture(&format!("generated/{name}.parquet"));
        let all = alike(&mut s, &format!("SELECT * FROM '{g}'"));
        assert!(!all.is_empty(), "{name}");
        alike(&mut s, &format!("SELECT count(*) FROM '{g}'"));
    }
    let f = fixture("parquet-testing/alltypes_plain.parquet");
    alike(
        &mut s,
        &format!(
            "SELECT bool_col, count(*), sum(int_col), min(id), max(timestamp_col) FROM '{f}' GROUP BY 1 ORDER BY 1"
        ),
    );
    alike(
        &mut s,
        &format!("SELECT id FROM '{f}' WHERE id IN (4, 7) OR id >= 6 ORDER BY id"),
    );
    // A pattern's files, several parts each.
    let dir = fixture("generated");
    alike(
        &mut s,
        &format!("SELECT count(*), count(DISTINCT 1) FROM '{dir}/types_v2_*.parquet'"),
    );
    // CSV: a file large enough to be split (no quotes), its NULLs, its
    // types, conditions sent; then one with quotes, read whole.
    let d = Dir::new("columns");
    let mut big = String::from("id,name,amount,day,ok\n");
    let mut i = 0u64;
    while big.len() < 9 << 20 {
        let name = if i.is_multiple_of(7) {
            String::new()
        } else {
            format!("n{}", i % 1000)
        };
        let amount = if i.is_multiple_of(11) {
            String::new()
        } else {
            format!("{}.{}", i % 977, i % 10)
        };
        big.push_str(&format!(
            "{i},{name},{amount},2026-{:02}-{:02},{}\n",
            1 + i % 12,
            1 + i % 28,
            i.is_multiple_of(3)
        ));
        i += 1;
    }
    let big = d.file("big.csv", big.as_bytes());
    for q in [
        "SELECT count(*), sum(id), sum(amount), min(day), max(day), count(name), count(ok) FROM '{f}'",
        "SELECT name, count(*), sum(amount) FROM '{f}' WHERE id > 1000 GROUP BY name ORDER BY 3 DESC, 1 LIMIT 5",
        "SELECT count(*) FROM '{f}' WHERE name IS NULL",
        "SELECT count(*) FROM '{f}' WHERE name IN ('n1', 'n500') AND ok",
        "SELECT id, name, day FROM '{f}' WHERE id BETWEEN 140000 AND 140010 ORDER BY id",
        "SELECT * FROM '{f}' WHERE id % 50000 = 7",
    ] {
        let got = alike(&mut s, &q.replace("{f}", &big));
        assert!(!got.is_empty(), "{q}");
    }
    let rows_in = alike(&mut s, &format!("SELECT count(*) FROM '{big}'"));
    assert_eq!(rows_in, vec![vec![i.to_string()]]);
    let quoted = d.file(
        "quoted.csv",
        b"id,note,n\n1,\"a, \"\"quoted\"\"\nline\",5\n2,,\n3,\"\",7\n4,plain,8\n",
    );
    assert_eq!(
        alike(
            &mut s,
            &format!("SELECT id, note, n FROM '{quoted}' ORDER BY id")
        ),
        vec![
            vec!["1", "a, \"quoted\"\nline", "5"],
            vec!["2", "NULL", "NULL"],
            vec!["3", "", "7"],
            vec!["4", "plain", "8"],
        ]
    );
    // An error reads alike: the line and the column named.
    let bad = d.file("bad.csv", b"a,b\n1,2\n2,x\n");
    s.execute(&format!(
        "CREATE FOREIGN TABLE bad (a int, b int) SERVER c OPTIONS (location '{bad}')"
    ))
    .unwrap_err();
    s.execute("CREATE SERVER c FOREIGN DATA WRAPPER csv")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE bad (a int, b int) SERVER c OPTIONS (location '{bad}')"
    ))
    .unwrap();
    let e1 = s.execute("SELECT sum(b) FROM bad").unwrap_err();
    s.execute("SET batch_size = 0").unwrap();
    let e2 = s.execute("SELECT sum(b) FROM bad").unwrap_err();
    s.execute("RESET batch_size").unwrap();
    assert_eq!(e1.message, e2.message);
    assert!(e1.message.contains("line 3, column b"), "{}", e1.message);
}

/// Serves `body` over HTTP on 127.0.0.1, ranges and HEAD answered, for
/// `requests` connections.
fn serve(body: Vec<u8>, requests: usize) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for _ in 0..requests {
            let Ok((mut c, _)) = l.accept() else { return };
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            let head = text.starts_with("HEAD");
            let range = text.lines().find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("range: bytes=")
                    .map(str::to_string)
            });
            let (status, part, extra) = match range {
                Some(r) => {
                    let (a, b) = r.trim().split_once('-').unwrap();
                    let a: usize = a.parse().unwrap();
                    let b: usize = b.parse::<usize>().unwrap().min(body.len() - 1);
                    (
                        "206 Partial Content",
                        body[a..=b].to_vec(),
                        format!("Content-Range: bytes {a}-{b}/{}\r\n", body.len()),
                    )
                }
                None => ("200 OK", body.clone(), String::new()),
            };
            let mut out = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
                part.len()
            )
            .into_bytes();
            if !head {
                out.extend_from_slice(&part);
            }
            let _ = c.write_all(&out);
        }
    });
    port
}

#[test]
fn files_over_http() {
    let mut s = session();
    let parquet = std::fs::read(fixture("parquet-testing/alltypes_plain.parquet")).unwrap();
    let port = serve(parquet, 64);
    let url = format!("http://127.0.0.1:{port}/data/alltypes_plain.parquet");
    // An administrator may reach the loopback address.
    assert_eq!(one(&mut s, &format!("SELECT sum(id) FROM '{url}'")), "28");
    // Anyone else only a listed URL.
    s.execute("CREATE ROLE ann LOGIN").unwrap();
    s.execute("SET ROLE ann").unwrap();
    let e = s
        .execute(&format!("SELECT count(*) FROM '{url}'"))
        .unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    s.execute("RESET ROLE").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_urls = 'http://127.0.0.1:{port}/data'"
    ))
    .unwrap();
    s.execute("SET ROLE ann").unwrap();
    assert_eq!(one(&mut s, &format!("SELECT count(*) FROM '{url}'")), "8");
    s.execute("RESET ROLE").unwrap();
    let csv_port = serve(CSV.as_bytes().to_vec(), 16);
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_csv('http://127.0.0.1:{csv_port}/x.csv')")
        ),
        "4"
    );
}

#[test]
fn local_files_only_under_external_roots() {
    let mut s = session();
    let d = Dir::new("roots");
    let f = d.file("a.csv", b"x\n1\n");
    s.execute("CREATE ROLE bob LOGIN").unwrap();
    s.execute("SET ROLE bob").unwrap();
    let e = s.execute(&format!("SELECT * FROM '{f}'")).unwrap_err();
    assert_eq!(e.code, "42501");
    s.execute("RESET ROLE").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_roots = '{}'",
        d.path()
    ))
    .unwrap();
    s.execute("SET ROLE bob").unwrap();
    assert_eq!(one(&mut s, &format!("SELECT x FROM '{f}'")), "1");
    // A pattern's files are checked one by one: none outside.
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{}/*.csv'", d.path())
        ),
        "1"
    );
    s.execute("RESET ROLE").unwrap();
}

// ---------------------------------------------------------------------
// http_json: HTTP JSON APIs (X10)
// ---------------------------------------------------------------------

/// A request an API test server was sent: its target and its headers
/// (names in lower case).
type Asked = Arc<std::sync::Mutex<Vec<(String, Vec<(String, String)>)>>>;

/// An answer: a status, extra headers, a body.
type Answer = (u16, Vec<(String, String)>, String);

/// An HTTP JSON API on 127.0.0.1: `answer(target, headers)` answers each
/// request (at most 200); what it was sent is kept.
fn api(answer: impl Fn(&str, &[(String, String)]) -> Answer + Send + 'static) -> (u16, Asked) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let asked: Asked = Arc::default();
    let log = asked.clone();
    std::thread::spawn(move || {
        for _ in 0..200 {
            let Ok((mut c, _)) = l.accept() else { return };
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            let mut lines = text.split("\r\n");
            let target = lines
                .next()
                .and_then(|l| l.split(' ').nth(1))
                .unwrap_or("")
                .to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            log.lock().unwrap().push((target.clone(), headers.clone()));
            let (status, extra, body) = answer(&target, &headers);
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&body);
            let _ = c.write_all(out.as_bytes());
        }
    });
    (port, asked)
}

fn targets(asked: &Asked) -> Vec<String> {
    asked
        .lock()
        .unwrap()
        .iter()
        .map(|(t, _)| t.clone())
        .collect()
}

/// The value of query parameter `name` in `target`.
fn query<'a>(target: &'a str, name: &str) -> Option<&'a str> {
    target
        .split_once('?')?
        .1
        .split('&')
        .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
}

/// `{"id": i, "name": "n<i>"}` for `ids`, as a JSON array.
fn items(ids: impl Iterator<Item = u64>) -> String {
    let v: Vec<String> = ids
        .map(|i| format!("{{\"id\": {i}, \"name\": \"n{i}\"}}"))
        .collect();
    format!("[{}]", v.join(", "))
}

fn ok(body: String) -> Answer {
    (200, Vec::new(), body)
}

#[test]
fn http_json_pages_by_link_header_cursor_offset_and_page() {
    let mut s = session();
    // Link: seven items, three a page; the next page's link relative.
    let (port, asked) = api(|t, _| {
        let page: u64 = query(t, "page").map_or(1, |p| p.parse().unwrap());
        let from = (page - 1) * 3 + 1;
        let mut links = vec![];
        if page < 3 {
            links.push((
                "Link".to_string(),
                format!(
                    "</items?page=1>; rel=\"first\", </items?page={}>; rel=\"next\"",
                    page + 1
                ),
            ));
        }
        (
            200,
            links,
            format!("{{\"data\": {}}}", items(from..=(from + 2).min(7))),
        )
    });
    let url = format!("http://127.0.0.1:{port}/items");
    assert_eq!(
        rows(
            &mut s,
            &format!(
                "SELECT count(*), sum(id), max(name) FROM read_http_json('{url}', path => 'data')"
            )
        ),
        vec![vec!["7", "28", "n7"]]
    );
    // The columns sampled from the first page, then three pages.
    assert_eq!(
        targets(&asked),
        ["/items", "/items", "/items?page=2", "/items?page=3"]
    );
    // pagination 'none': one page whatever the Link says.
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_http_json('{url}', path => 'data', pagination => 'none')"
            )
        ),
        "3"
    );

    // A cursor: a token sent back, then a URL followed.
    let (port, asked) = api(|t, _| {
        let (ids, next) = match (query(t, "after"), t.contains("/second")) {
            (None, false) => (1..=2, "\"c2\"".to_string()),
            (Some("c2"), false) => (3..=4, "\"/second?x=1\"".to_string()),
            (_, true) => (5..=5, "null".to_string()),
            _ => panic!("{t}"),
        };
        ok(format!(
            "{{\"items\": {}, \"meta\": {{\"next_cursor\": {next}}}}}",
            items(ids)
        ))
    });
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT string_agg(name, ',' ORDER BY id) FROM read_http_json('http://127.0.0.1:{port}/list', path => 'items', pagination => 'cursor', next_path => 'meta.next_cursor', cursor_param => 'after')"
            )
        ),
        "n1,n2,n3,n4,n5"
    );
    assert_eq!(
        targets(&asked)[1..],
        ["/list", "/list?after=c2", "/second?x=1"]
    );

    // Offsets: ten items, four a page; the short third page is the last.
    let (port, asked) = api(|t, _| {
        let off: u64 = query(t, "start").unwrap().parse().unwrap();
        let n: u64 = query(t, "count").unwrap().parse().unwrap();
        ok(items(off + 1..=(off + n).min(10)))
    });
    s.execute(&format!(
        "CREATE SERVER offs FOREIGN DATA WRAPPER http_json OPTIONS (base_url 'http://127.0.0.1:{port}')"
    ))
    .unwrap();
    s.execute(
        "CREATE FOREIGN TABLE offs_items (id bigint, name text) SERVER offs OPTIONS (url '/things', pagination 'offset', offset_param 'start', limit_param 'count', page_size '4')",
    )
    .unwrap();
    assert_eq!(one(&mut s, "SELECT sum(id) FROM offs_items"), "55");
    assert_eq!(
        targets(&asked),
        [
            "/things?start=0&count=4",
            "/things?start=4&count=4",
            "/things?start=8&count=4"
        ]
    );

    // Pages from 0: an empty page is the last.
    let (port, asked) = api(|t, _| {
        let p: u64 = query(t, "p").unwrap().parse().unwrap();
        ok(if p < 2 {
            items(p * 2 + 1..=p * 2 + 2)
        } else {
            "[]".into()
        })
    });
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_http_json('http://127.0.0.1:{port}/v', pagination => 'page', page_param => 'p', page_start => 0, columns => 'id bigint, name text')"
            )
        ),
        "4"
    );
    assert_eq!(targets(&asked), ["/v?p=0", "/v?p=1", "/v?p=2"]);
}

#[test]
fn http_json_key_columns_are_bound_from_the_filters() {
    let mut s = session();
    // /repos/{owner}/issues[?state=…]: items without their owner.
    let (port, asked) = api(|t, _| {
        let (path, _) = t.split_once('?').unwrap_or((t, ""));
        let owner = path.split('/').nth(2).unwrap().to_string();
        let state = query(t, "state");
        let all = [(1, "open"), (2, "closed"), (3, "open")];
        let v: Vec<String> = all
            .iter()
            .filter(|(_, st)| state.is_none_or(|s| s == *st))
            .map(|(n, st)| {
                format!("{{\"number\": {n}, \"state\": \"{st}\", \"title\": \"{owner}-{n}\"}}")
            })
            .collect();
        ok(format!("{{\"items\": [{}]}}", v.join(",")))
    });
    s.execute(&format!(
        "CREATE SERVER gh FOREIGN DATA WRAPPER http_json OPTIONS (base_url 'http://127.0.0.1:{port}', pagination 'none')"
    ))
    .unwrap();
    s.execute(
        "CREATE FOREIGN TABLE issues (owner text, number bigint, state text, title text) SERVER gh OPTIONS (url '/repos/{owner}/issues', params 'owner, state?', path 'items')",
    )
    .unwrap();
    // A required key column without a value: an error naming it.
    let e = s.execute("SELECT * FROM issues").unwrap_err();
    assert_eq!(e.code, "42P10", "{e}");
    assert!(e.message.contains("owner"), "{e}");
    assert!(
        e.hint.as_deref().unwrap_or("").contains("WHERE owner = …"),
        "{e:?}"
    );
    let e = s
        .execute("SELECT * FROM issues WHERE owner > 'a'")
        .unwrap_err();
    assert_eq!(e.code, "42P10", "{e}");
    assert!(targets(&asked).is_empty());
    // `=`: the owner in the path, its value in the rows.
    assert_eq!(
        rows(
            &mut s,
            "SELECT owner, number, title FROM issues WHERE owner = 'ann' ORDER BY number"
        ),
        vec![
            vec!["ann", "1", "ann-1"],
            vec!["ann", "2", "ann-2"],
            vec!["ann", "3", "ann-3"]
        ]
    );
    // `IN`: a request a value; the optional state in the query.
    asked.lock().unwrap().clear();
    assert_eq!(
        rows(
            &mut s,
            "SELECT owner, number FROM issues WHERE owner IN ('ann', 'bob') AND state = 'open' ORDER BY owner, number"
        ),
        vec![
            vec!["ann", "1"],
            vec!["ann", "3"],
            vec!["bob", "1"],
            vec!["bob", "3"]
        ]
    );
    let mut t = targets(&asked);
    t.sort();
    assert_eq!(
        t,
        [
            "/repos/ann/issues?state=open",
            "/repos/bob/issues?state=open"
        ]
    );
    // A value that needs encoding; two conditions on one key intersect.
    asked.lock().unwrap().clear();
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM issues WHERE owner IN ('a b', 'c') AND owner = 'a b'"
        ),
        "3"
    );
    assert_eq!(targets(&asked), ["/repos/a%20b/issues"]);
    // EXPLAIN shows what was sent.
    let plan = rows(
        &mut s,
        "EXPLAIN SELECT number FROM issues WHERE owner = 'ann' LIMIT 1",
    )
    .concat()
    .join("\n");
    assert!(
        plan.contains("Sent: owner = 'ann'") && plan.contains("Limit Sent: 1"),
        "{plan}"
    );

    // An IN joined into one parameter; items carrying their key.
    let (port, asked) = api(|t, _| {
        let ids: Vec<u64> = query(t, "ids")
            .unwrap()
            .split("%2C")
            .map(|i| i.parse().unwrap())
            .collect();
        ok(items(ids.into_iter()))
    });
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT string_agg(name, ',' ORDER BY id) FROM read_http_json('http://127.0.0.1:{port}/users', params => 'id=ids', list_separator => ',', columns => 'id bigint, name text') WHERE id IN (3, 1, 2)"
            )
        ),
        "n1,n2,n3"
    );
    assert_eq!(targets(&asked).len(), 1);
    // Columns are not sampled when a key column needs a value.
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('http://127.0.0.1:{port}/users', params => 'id')"
        ))
        .unwrap_err();
    assert_eq!(e.code, "42P10", "{e}");
    assert!(
        e.hint.as_deref().unwrap_or("").contains("columns =>"),
        "{e:?}"
    );
}

#[test]
fn http_json_limit_stops_fetching() {
    let mut s = session();
    // Ten pages of two, each linking the next (a relative link).
    let (port, asked) = api(|t, _| {
        let page: u64 = query(t, "page").map_or(1, |p| p.parse().unwrap());
        let mut h = vec![];
        if page < 10 {
            h.push((
                "Link".to_string(),
                format!("<?page={}>; rel=\"next\"", page + 1),
            ));
        }
        (200, h, items(page * 2 - 1..=page * 2))
    });
    s.execute(&format!(
        "CREATE SERVER pages FOREIGN DATA WRAPPER http_json OPTIONS (url 'http://127.0.0.1:{port}/n')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE paged (id bigint, name text) SERVER pages")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id FROM paged LIMIT 3"),
        vec![vec!["1"], vec!["2"], vec!["3"]]
    );
    assert_eq!(targets(&asked), ["/n", "/n?page=2"]);
    asked.lock().unwrap().clear();
    assert_eq!(
        one(&mut s, "SELECT name FROM paged WHERE id >= 5 LIMIT 1"),
        "n5"
    );
    assert_eq!(targets(&asked).len(), 3);
    asked.lock().unwrap().clear();
    assert_eq!(one(&mut s, "SELECT count(*) FROM paged"), "20");
    assert_eq!(targets(&asked).len(), 10);
    // max_pages: an error, not rows silently missing.
    s.execute("DROP FOREIGN TABLE paged").unwrap();
    s.execute(
        "CREATE FOREIGN TABLE paged (id bigint, name text) SERVER pages OPTIONS (max_pages '4')",
    )
    .unwrap();
    let e = s.execute("SELECT count(*) FROM paged").unwrap_err();
    assert_eq!(e.code, "54000", "{e}");
    assert_eq!(
        one(
            &mut s,
            "SELECT count(*) FROM (SELECT id FROM paged LIMIT 8) t"
        ),
        "8"
    );
}

#[test]
fn http_json_errors_secrets_and_what_may_be_read() {
    let mut s = session();
    nucleus_sql::ext::secrets::set_keyring(Some(Arc::new(nucleus_sql::ext::secrets::StaticKey(
        [5; 32],
    ))));
    let (other, other_asked) = api(|_, _| ok(items(9..=9)));
    let (port, asked) = api(move |t, _| match t {
        "/ok/items" => (
            200,
            vec![("Link".into(), "</ok/items2>; rel=next".into())],
            items(1..=2),
        ),
        "/ok/items2" => ok(items(3..=3)),
        "/ok/leaves" => (
            200,
            vec![("Link".into(), "</elsewhere/x>; rel=next".into())],
            items(1..=1),
        ),
        "/ok/away" => (
            200,
            vec![(
                "Link".into(),
                format!("<http://127.0.0.1:{other}/x>; rel=next"),
            )],
            items(1..=1),
        ),
        "/ok/broken" => (500, vec![], "{\"error\": \"down\"}".into()),
        _ => (404, vec![], "{}".into()),
    });
    let base = format!("http://127.0.0.1:{port}");
    // An HTTP error names the status.
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/ok/broken', columns => 'id bigint')"
        ))
        .unwrap_err();
    assert!(
        e.message.contains("HTTP 500") && e.message.contains("down"),
        "{e}"
    );
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/gone', columns => 'id bigint')"
        ))
        .unwrap_err();
    assert!(e.message.contains("HTTP 404"), "{e}");
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_http_json('{base}/gone', columns => 'id bigint', not_found => 'empty')"
            )
        ),
        "0"
    );
    // Options are checked; a credential as text is refused.
    for bad in [
        "pagination => 'sideways'",
        "pagination => 'cursor'",
        "params => 'a=?'",
        "header_name => 'X Key'",
        "api_key => 'k'",
    ] {
        let e = s
            .execute(&format!(
                "SELECT * FROM read_http_json('{base}/ok/items', columns => 'id bigint', {bad})"
            ))
            .unwrap_err();
        assert_eq!(e.code, "22023", "{bad}: {e}");
    }

    // The secret as a bearer token, or in a header of the API's own.
    s.execute("CREATE SECRET api_token VALUE 's3cr3t'").unwrap();
    s.execute(&format!(
        "CREATE SERVER bearer FOREIGN DATA WRAPPER http_json OPTIONS (base_url '{base}', secret 'api_token')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE b_items (id bigint) SERVER bearer OPTIONS (url '/ok/items')")
        .unwrap();
    asked.lock().unwrap().clear();
    assert_eq!(one(&mut s, "SELECT sum(id) FROM b_items"), "6");
    for (_, h) in asked.lock().unwrap().clone() {
        assert!(
            h.contains(&("authorization".into(), "Bearer s3cr3t".into())),
            "{h:?}"
        );
    }
    s.execute(&format!(
        "CREATE SERVER keyed FOREIGN DATA WRAPPER http_json OPTIONS (base_url '{base}', secret 'api_token', header_name 'X-Api-Key')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE k_items (id bigint) SERVER keyed OPTIONS (url '/ok/items')")
        .unwrap();
    asked.lock().unwrap().clear();
    assert_eq!(one(&mut s, "SELECT count(*) FROM k_items"), "3");
    let h = asked.lock().unwrap()[0].1.clone();
    assert!(h.contains(&("x-api-key".into(), "s3cr3t".into())), "{h:?}");
    assert!(!h.iter().any(|(k, _)| k == "authorization"), "{h:?}");
    // A next page at another origin does not get the secret.
    s.execute("CREATE FOREIGN TABLE away (id bigint) SERVER keyed OPTIONS (url '/ok/away')")
        .unwrap();
    let e = s.execute("SELECT count(*) FROM away").unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    assert!(other_asked.lock().unwrap().is_empty());

    // Anyone but an administrator reads only listed URLs: each page's.
    s.execute("CREATE ROLE ann LOGIN").unwrap();
    s.execute("SET ROLE ann").unwrap();
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/ok/items', columns => 'id bigint')"
        ))
        .unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    s.execute("RESET ROLE").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_urls = '{base}/ok'"
    ))
    .unwrap();
    s.execute("SET ROLE ann").unwrap();
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT sum(id) FROM read_http_json('{base}/ok/items')")
        ),
        "6"
    );
    asked.lock().unwrap().clear();
    let e = s
        .execute(&format!(
            "SELECT count(*) FROM read_http_json('{base}/ok/leaves', columns => 'id bigint')"
        ))
        .unwrap_err();
    assert_eq!(e.code, "42501", "{e}");
    assert_eq!(targets(&asked), ["/ok/leaves"]);
    s.execute("RESET ROLE").unwrap();
}

// ---------------------------------------------------------------------
// Patterns at any depth, hive partitions, file names (§M24.5 Y1)
// ---------------------------------------------------------------------

#[test]
fn hive_partitions_and_file_names() {
    let mut s = session();
    let d = Dir::new("hive");
    let put = |rel: &str, data: &[u8]| {
        let p = d.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    };
    put("year=2024/month=1/a.csv", b"id,v\n1,a\n2,b\n");
    put("year=2024/month=2/b.csv", b"id,v\n3,c\n");
    put("year=2025/month=1/c.csv", b"id,v\n4,d\n");
    put("year=2025/month=1/notes.txt", b"not a table");
    // Read only when a condition on the year does not rule it out.
    put("year=2026/month=1/bad.csv", b"id,v\nnot a number,e\n");
    let p = format!("{}/*/*/*.csv", d.path());
    let deep = format!("{}/**/*.csv", d.path());
    let few = format!("{}/year=202?/*/*.csv", d.path());
    // The keys as columns typed by their values; a condition on one
    // sends no file it rules out to be read.
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT year + 1, month, id, v FROM '{p}' WHERE year <= 2025 ORDER BY id")
        ),
        vec![
            vec!["2025", "1", "1", "a"],
            vec!["2025", "1", "2", "b"],
            vec!["2025", "2", "3", "c"],
            vec!["2026", "1", "4", "d"],
        ]
    );
    // count(*) reads no column: every file counted, none parsed.
    assert_eq!(one(&mut s, &format!("SELECT count(*) FROM '{p}'")), "5");
    let e = s
        .execute(&format!("SELECT sum(id) FROM '{p}'"))
        .unwrap_err();
    assert_eq!(e.code, "22P02", "{e}");
    assert!(e.message.contains("bad.csv"), "{e}");
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM '{deep}' WHERE year IN (2024, 2025)")
        ),
        "4"
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT sum(id) FROM '{few}' WHERE year < 2026 AND month = 1")
        ),
        "7"
    );
    // The same as columns, on one thread and several.
    alike(
        &mut s,
        &format!(
            "SELECT year, month, count(*), sum(id) FROM '{p}' WHERE year <> 2026 GROUP BY 1, 2 ORDER BY 1, 2"
        ),
    );
    // The file's location as a column; the keys left out when asked.
    let name = one(
        &mut s,
        &format!(
            "SELECT f FROM read_csv('{p}', filename_column => 'f') WHERE year < 2026 AND id = 3"
        ),
    );
    assert!(name.ends_with("/year=2024/month=2/b.csv"), "{name}");
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_csv('{p}', filename_column => 'f') \
                 WHERE f LIKE '%month=2%'"
            )
        ),
        "1"
    );
    let plain = rows(
        &mut s,
        &format!(
            "SELECT * FROM read_csv('{}/year=2024/*/*.csv', hive_partitioning => 'false') ORDER BY id",
            d.path()
        ),
    );
    assert_eq!(plain, vec![vec!["1", "a"], vec!["2", "b"], vec!["3", "c"]]);
    // A foreign table: its columns asked of the files once.
    s.execute("CREATE SERVER files FOREIGN DATA WRAPPER csv")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE parts SERVER files OPTIONS (location '{p}', filename_column 'source')"
    ))
    .unwrap();
    assert_eq!(
        one(
            &mut s,
            "SELECT string_agg(name || ' ' || type, ', ' ORDER BY position) \
             FROM nc_catalog.foreign_columns WHERE table_name = 'parts'"
        ),
        "id bigint, v text, year bigint, month bigint, source text"
    );
    assert_eq!(
        one(&mut s, "SELECT max(id) FROM parts WHERE year = 2025"),
        "4"
    );
    // NULL's partition, Hive's name for it; keys escaped as Hive writes them.
    put("k=__HIVE_DEFAULT_PARTITION__/x.csv", b"a\n1\n");
    put("k=a%2Fb/y.csv", b"a\n2\n");
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT k, a FROM '{}/k=*/*.csv' ORDER BY a", d.path())
        ),
        vec![vec!["NULL", "1"], vec!["a/b", "2"]]
    );
    // A key that is also a column, and files whose keys differ.
    put("dup/id=1/z.csv", b"id\n5\n");
    let e = s
        .execute(&format!("SELECT * FROM '{}/dup/*/*.csv'", d.path()))
        .unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_csv('{}/dup/*/*.csv', hive_partitioning => 'false')",
                d.path()
            )
        ),
        "1"
    );
    let e = s
        .execute(&format!(
            "SELECT * FROM read_csv('{}/**/*.csv', hive_partitioning => 'true')",
            d.path()
        ))
        .unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
}

#[test]
fn parquet_partitions_read_as_columns() {
    let mut s = session();
    let d = Dir::new("hive-parquet");
    let f = std::fs::read(fixture("parquet-testing/alltypes_plain.parquet")).unwrap();
    for (k, v) in [("region", "eu"), ("region", "us")] {
        let dir = d.0.join(format!("{k}={v}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("part-0.parquet"), &f).unwrap();
    }
    let p = format!("{}/*/*.parquet", d.path());
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT region, count(*), sum(id) FROM '{p}' GROUP BY 1 ORDER BY 1")
        ),
        vec![vec!["eu", "8", "28"], vec!["us", "8", "28"]]
    );
    alike(
        &mut s,
        &format!(
            "SELECT region, id, bool_col FROM '{p}' WHERE region = 'us' AND id > 3 ORDER BY id"
        ),
    );
    alike(
        &mut s,
        &format!("SELECT count(*) FROM '{p}' WHERE region = 'eu'"),
    );
}

// ---------------------------------------------------------------------
// A CSV file's dialect guessed (§M24.5 Y2)
// ---------------------------------------------------------------------

#[test]
fn csv_delimiters_and_headers_are_guessed() {
    let mut s = session();
    let d = Dir::new("sniff");
    // Semicolons (as spreadsheets in many locales write), pipes, tabs.
    let semi = d.file(
        "semi.csv",
        b"id;name;price\n1;apple;1,5\n2;\"pear; green\";2\n",
    );
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, name, price FROM '{semi}' ORDER BY id")
        ),
        vec![vec!["1", "apple", "1,5"], vec!["2", "pear; green", "2"]]
    );
    let pipe = d.file("pipe.txt.csv", b"a|b\n1|x\n2|y\n");
    assert_eq!(one(&mut s, &format!("SELECT sum(a) FROM '{pipe}'")), "3");
    let tab = d.file("tab.csv", b"a\tb\n1\tx, y\n");
    assert_eq!(one(&mut s, &format!("SELECT b FROM '{tab}'")), "x, y");
    // No header: the first line's values are of the columns' types.
    let bare = d.file("bare.csv", b"1,apple,2026-01-01\n2,pear,2026-01-02\n");
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT column1 + 1, column2, column3 + 1 FROM '{bare}' ORDER BY 1")
        ),
        vec![
            vec!["2", "apple", "2026-01-02"],
            vec!["3", "pear", "2026-01-03"]
        ]
    );
    // A header of names over numbers; text only: a header.
    let named = d.file("named.csv", b"x,y\n1,2\n");
    assert_eq!(one(&mut s, &format!("SELECT x + y FROM '{named}'")), "3");
    let words = d.file("words.csv", b"a,b\nc,d\n");
    assert_eq!(one(&mut s, &format!("SELECT b FROM '{words}'")), "d");
    // What the options say is kept.
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_csv('{bare}', header => 'true')")
        ),
        "1"
    );
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT column1 FROM read_csv('{semi}', delimiter => ',', header => 'false') LIMIT 1"
            )
        ),
        "id;name;price"
    );
}

#[test]
fn a_parquet_footer_kept_is_one_of_the_file_as_it_is() {
    let mut s = session();
    let d = Dir::new("footer");
    let a = std::fs::read(fixture("parquet-testing/alltypes_plain.parquet")).unwrap();
    let b = std::fs::read(fixture("generated/types_v1_snappy.parquet")).unwrap();
    let f = d.file("t.parquet", &a);
    let q = format!("SELECT count(*) FROM '{f}'");
    assert_eq!(one(&mut s, &q), "8");
    // Kept: the same answer, the footer not read again.
    assert_eq!(one(&mut s, &q), "8");
    // Another file at the same place: its own footer.
    std::fs::write(&f, &b).unwrap();
    let n = one(&mut s, &q);
    assert_ne!(n, "8");
    std::fs::write(&f, &a).unwrap();
    assert_eq!(one(&mut s, &q), "8");
}

// ---------------------------------------------------------------------
// hf://: the Hugging Face Hub (§M24.5 Y2)
// ---------------------------------------------------------------------

/// A Hub on 127.0.0.1 with `files` (path → bytes) in the dataset
/// `o/n` at the revision `main`: its tree (one entry a page, by a `Link`
/// header's cursor, as the Hub pages) and each file's `resolve`
/// address (ranges, HEAD).  What it was asked is kept.
fn hub(files: Vec<(&'static str, Vec<u8>)>) -> (u16, Asked) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let asked: Asked = Arc::default();
    let log = asked.clone();
    std::thread::spawn(move || {
        for _ in 0..400 {
            let Ok((mut c, _)) = l.accept() else { return };
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&req).to_string();
            let target = text.split(' ').nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push((target.clone(), Vec::new()));
            let head = text.starts_with("HEAD");
            let (status, extra, body): (&str, String, Vec<u8>) = if let Some(q) =
                target.strip_prefix("/api/datasets/o/n/tree/main/data?recursive=true")
            {
                let at: usize = q.strip_prefix("&cursor=").map_or(0, |c| c.parse().unwrap());
                let item = |p: &str| format!(r#"{{"type":"file","path":"{p}","size":1}}"#);
                let mut page = vec![r#"{"type":"directory","path":"data/sub"}"#.to_string()];
                page.extend(files.get(at).map(|(p, _)| item(p)));
                let link = if at + 1 < files.len() {
                    format!(
                        "Link: </api/datasets/o/n/tree/main/data?recursive=true&cursor={}>; rel=\"next\"\r\n",
                        at + 1
                    )
                } else {
                    String::new()
                };
                ("200 OK", link, format!("[{}]", page.join(",")).into_bytes())
            } else if let Some(p) = target.strip_prefix("/datasets/o/n/resolve/main/") {
                match files.iter().find(|(f, _)| *f == p) {
                    None => ("404 Not Found", String::new(), Vec::new()),
                    Some((_, b)) => {
                        let range = text.lines().find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_string)
                        });
                        match range {
                            Some(r) => {
                                let (a, z) = r.trim().split_once('-').unwrap();
                                let a: usize = a.parse().unwrap();
                                let z = z.parse::<usize>().unwrap().min(b.len() - 1);
                                (
                                    "206 Partial Content",
                                    format!("Content-Range: bytes {a}-{z}/{}\r\n", b.len()),
                                    b[a..=z].to_vec(),
                                )
                            }
                            None => ("200 OK", String::new(), b.clone()),
                        }
                    }
                }
            } else {
                ("404 Not Found", String::new(), Vec::new())
            };
            let mut out = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"e1\"\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            if !head {
                out.extend_from_slice(&body);
            }
            let _ = c.write_all(&out);
        }
    });
    (port, asked)
}

#[test]
fn files_of_the_hugging_face_hub() {
    let mut s = session();
    let parquet = std::fs::read(fixture("parquet-testing/alltypes_plain.parquet")).unwrap();
    let (port, asked) = hub(vec![
        ("data/train-0.parquet", parquet.clone()),
        ("data/train-1.parquet", parquet),
        ("data/notes.csv", b"a,b\n1,x\n2,y\n".to_vec()),
    ]);
    let at = format!("endpoint => 'http://127.0.0.1:{port}'");
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT b FROM read_csv('hf://datasets/o/n/data/notes.csv', {at}) WHERE a = 2"
            )
        ),
        "y"
    );
    // A pattern: the tree listed, every page of it.
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_parquet('hf://datasets/o/n/data/*.parquet', {at}) WHERE id > 3"
            )
        ),
        "8"
    );
    assert!(
        targets(&asked).iter().any(|t| t.contains("cursor=2")),
        "{:?}",
        targets(&asked)
    );
    let e = s
        .execute(&format!(
            "SELECT * FROM read_csv('hf://datasets/o/n/data/missing.csv', {at})"
        ))
        .unwrap_err();
    assert_eq!(e.code, "42704", "{e}");
    let e = s
        .execute("SELECT * FROM 'hf://datasets/o/data.csv'")
        .unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
}

// ---------------------------------------------------------------------
// What was read, and with whose secret (§M24.5 Y3)
// ---------------------------------------------------------------------

#[test]
fn reads_named_in_the_audit_log_and_secrets_by_place() {
    let mut s = session();
    let d = Dir::new("audited");
    let f = d.file("a.csv", b"x\n1\n");
    let last = "SELECT detail FROM nc_catalog.audit ORDER BY seq DESC LIMIT 1";
    s.execute(&format!(
        "ALTER DATABASE nucleus SET audit_sources = '{}'",
        d.path()
    ))
    .unwrap();
    assert_eq!(one(&mut s, &format!("SELECT x FROM '{f}'")), "1");
    let detail = one(&mut s, last);
    assert!(detail.ends_with(&format!("\n-- read: {f}")), "{detail}");
    // Read elsewhere: not recorded.
    let other = Dir::new("unaudited");
    let g = other.file("b.csv", b"x\n2\n");
    let before = one(&mut s, "SELECT count(*) FROM nc_catalog.audit");
    assert_eq!(one(&mut s, &format!("SELECT x FROM '{g}'")), "2");
    assert_eq!(one(&mut s, "SELECT count(*) FROM nc_catalog.audit"), before);

    // A secret for a place: sent to it, by the longest prefix.
    let (port, asked) = api(|_, _| (200, vec![], format!("{{\"data\": {}}}", items(1..=2))));
    let base = format!("http://127.0.0.1:{port}");
    s.execute("CREATE SECRET hub VALUE 'tok1'").unwrap();
    s.execute("CREATE SECRET deeper VALUE 'tok2'").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET foreign_secrets = '{base}/ = hub, {base}/deep/ = deeper'"
    ))
    .unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET audit_sources = '{base}/'"
    ))
    .unwrap();
    let bearer = |asked: &Asked| -> Vec<Option<String>> {
        asked
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| {
                h.iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.clone())
            })
            .collect()
    };
    let read = |s: &mut Session, path: &str| {
        one(
            s,
            &format!("SELECT count(*) FROM read_http_json('{base}{path}', path => 'data')"),
        )
    };
    assert_eq!(read(&mut s, "/items?key=k1"), "2");
    let sent = bearer(&asked);
    assert!(
        !sent.is_empty() && sent.iter().all(|b| b.as_deref() == Some("Bearer tok1")),
        "{sent:?}"
    );
    // The URL's query, which may hold a key, is not in the log.
    let detail = one(&mut s, last);
    assert!(
        detail.ends_with(&format!("\n-- read: {base}/items")),
        "{detail}"
    );
    asked.lock().unwrap().clear();
    assert_eq!(read(&mut s, "/deep/items"), "2");
    assert!(
        bearer(&asked)
            .iter()
            .all(|b| b.as_deref() == Some("Bearer tok2"))
    );
    // A secret named wins over the place's.
    asked.lock().unwrap().clear();
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_http_json('{base}/deep/items', path => 'data', secret => 'hub')"
            )
        ),
        "2"
    );
    assert!(
        bearer(&asked)
            .iter()
            .all(|b| b.as_deref() == Some("Bearer tok1"))
    );
    // A reader who may not use the secret: none sent.
    s.execute("CREATE ROLE carl LOGIN").unwrap();
    s.execute(&format!(
        "ALTER DATABASE nucleus SET external_urls = '{base}/'"
    ))
    .unwrap();
    s.execute("SET ROLE carl").unwrap();
    asked.lock().unwrap().clear();
    assert_eq!(read(&mut s, "/items"), "2");
    assert!(
        bearer(&asked).iter().all(Option::is_none),
        "{:?}",
        bearer(&asked)
    );
    s.execute("RESET ROLE").unwrap();
    s.execute("GRANT USAGE ON SECRET hub TO carl").unwrap();
    s.execute("SET ROLE carl").unwrap();
    asked.lock().unwrap().clear();
    assert_eq!(read(&mut s, "/items"), "2");
    assert!(
        bearer(&asked)
            .iter()
            .all(|b| b.as_deref() == Some("Bearer tok1"))
    );
    s.execute("RESET ROLE").unwrap();
    let e = s
        .execute("ALTER DATABASE nucleus SET foreign_secrets = 'no pair here'")
        .unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
}

/// A directory copied, its files and subdirectories.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &t);
        } else {
            std::fs::copy(e.path(), t).unwrap();
        }
    }
}

#[test]
fn delta_tables_by_version_with_deletion_vectors() {
    let mut s = session();
    let expected = std::fs::read_to_string(fixture("delta/expected.txt")).unwrap();
    let mut newest = std::collections::BTreeMap::new();
    // Every version of each table as delta-rs reads it: a checkpoint, a
    // delete rewriting files, deletion vectors inline and in a file.
    for line in expected.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let (table, version, amount, ids) = (f[0], f[1], f[2], f[3]);
        let root = fixture(&format!("delta/{table}"));
        let got: Vec<String> = rows(
            &mut s,
            &format!("SELECT id FROM read_delta('{root}', version => '{version}') ORDER BY id"),
        )
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect();
        assert_eq!(got.join(","), ids, "{table} at {version}");
        let sum: f64 = one(
            &mut s,
            &format!("SELECT sum(amount) FROM read_delta('{root}', version => '{version}')"),
        )
        .parse()
        .unwrap();
        assert!(
            (sum - amount.parse::<f64>().unwrap()).abs() < 1e-6,
            "{table} at {version}"
        );
        newest.insert(table.to_string(), (ids.to_string(), version.to_string()));
    }
    // The newest without a version; the partition column typed, NULL
    // where Hive's default partition is.
    let sales = fixture("delta/sales");
    let (ids, _) = &newest["sales"];
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_delta('{sales}')")
        ),
        ids.split(',').count().to_string()
    );
    assert_eq!(
        rows(
            &mut s,
            &format!(
                "SELECT region, count(*) FROM read_delta('{sales}') GROUP BY 1 ORDER BY 1 NULLS LAST"
            )
        ),
        vec![
            vec!["ap", "15"],
            vec!["eu", "12"],
            vec!["us", "15"],
            vec!["NULL", "18"]
        ]
    );
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_delta('{sales}') WHERE region IS NULL")
        ),
        "18"
    );
    // Rows and columns agree, with deletion vectors (read as rows) and
    // without (version 3).
    for v in ["3", "5"] {
        alike(
            &mut s,
            &format!(
                "SELECT region, count(*), sum(id), min(day), max(note) FROM \
                 read_delta('{sales}', version => '{v}') WHERE id > 7 GROUP BY 1 ORDER BY 1"
            ),
        );
    }
    // As a foreign table; its columns asked of the log.
    s.execute("CREATE SERVER lake FOREIGN DATA WRAPPER delta")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE sales_v1 SERVER lake OPTIONS (location '{sales}', version '1')"
    ))
    .unwrap();
    assert_eq!(one(&mut s, "SELECT count(*) FROM sales_v1"), "60");
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, type FROM nc_catalog.foreign_columns \
             WHERE table_name = 'sales_v1' ORDER BY position"
        ),
        vec![
            vec!["id", "bigint"],
            vec!["region", "text"],
            vec!["amount", "double precision"],
            vec!["day", "date"],
            vec!["note", "text"]
        ]
    );
    // A version past the newest.
    let e = s
        .execute(&format!(
            "SELECT * FROM read_delta('{sales}', version => '99')"
        ))
        .unwrap_err();
    assert_eq!(e.code, "42704", "{e}");
    assert!(e.message.contains("no version 99"), "{e}");
    // Files a partition's value or the statistics rule out are not
    // opened: their data gone, the reads that need them fail, the others
    // do not.
    let d = Dir::new("delta");
    let copy = d.0.join("plain");
    copy_dir(Path::new(&fixture("delta/plain")), &copy);
    let copy_s = copy.to_string_lossy().replace('\\', "/");
    let first = one(
        &mut s,
        &format!(
            "SELECT f FROM read_parquet('{copy_s}/*.parquet', filename_column => 'f') WHERE id = 0"
        ),
    );
    std::fs::remove_file(&first).unwrap();
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_delta('{copy_s}') WHERE id >= 100")
        ),
        "300"
    );
    assert!(
        s.execute(&format!(
            "SELECT count(*) FROM read_delta('{copy_s}') WHERE id < 50"
        ))
        .is_err()
    );
    let copy = d.0.join("sales");
    copy_dir(Path::new(&sales), &copy);
    let copy_s = copy.to_string_lossy().replace('\\', "/");
    for f in std::fs::read_dir(copy.join("region=us")).unwrap() {
        std::fs::remove_file(f.unwrap().path()).unwrap();
    }
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT count(*) FROM read_delta('{copy_s}') WHERE region IN ('eu', 'ap')")
        ),
        "27"
    );
    // A table whose reader needs a feature not known here.
    let odd = d.0.join("odd");
    std::fs::create_dir_all(odd.join("_delta_log")).unwrap();
    std::fs::write(
        odd.join("_delta_log/00000000000000000000.json"),
        "{\"protocol\":{\"minReaderVersion\":3,\"minWriterVersion\":7,\
         \"readerFeatures\":[\"typeWidening\"],\"writerFeatures\":[]}}\n",
    )
    .unwrap();
    let e = s
        .execute(&format!(
            "SELECT * FROM read_delta('{}')",
            odd.to_string_lossy().replace('\\', "/")
        ))
        .unwrap_err();
    assert_eq!(e.code, "0A000", "{e}");
    assert!(e.message.contains("typeWidening"), "{e}");
}

#[test]
fn iceberg_tables_by_snapshot_with_deletes() {
    let mut s = session();
    let expected = std::fs::read_to_string(fixture("iceberg/expected.txt")).unwrap();
    let root = fixture("iceberg/sales");
    let read = |opts: &str| format!("read_iceberg('{root}', moved_paths => 'true'{opts})");
    let lines: Vec<Vec<String>> = expected
        .lines()
        .map(|l| l.split(' ').map(str::to_string).collect())
        .collect();
    // Every snapshot as PyIceberg reads it (the last, with equality
    // deletes, as the generator works it out): appends, a delete
    // rewriting files, a column renamed and one added, position deletes,
    // equality deletes.
    for f in &lines {
        let (sid, amount, ids) = (&f[1], &f[2], &f[4]);
        let t = read(&format!(", snapshot_id => '{sid}'"));
        let got: Vec<String> = rows(&mut s, &format!("SELECT id FROM {t} ORDER BY id"))
            .into_iter()
            .map(|mut r| r.remove(0))
            .collect();
        assert_eq!(got.join(","), *ids, "snapshot {sid}");
        let sum: f64 = one(&mut s, &format!("SELECT sum(amount) FROM {t}"))
            .parse()
            .unwrap();
        assert!(
            (sum - amount.parse::<f64>().unwrap()).abs() < 1e-6,
            "snapshot {sid}"
        );
    }
    let newest = lines.last().unwrap();
    let all = read("");
    assert_eq!(
        one(&mut s, &format!("SELECT count(*) FROM {all}")),
        newest[4].split(',').count().to_string()
    );
    // The renamed column read from files written before (by its field
    // id); the added one NULL there.
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT id, remark, extra FROM {all} WHERE id IN (3, 7, 65) ORDER BY id")
        ),
        vec![
            vec!["3", "n3", "NULL"],
            vec!["7", "NULL", "NULL"],
            vec!["65", "n65", "650"]
        ]
    );
    // An older snapshot by its own schema.
    let first = read(&format!(", snapshot_id => '{}'", lines[0][1]));
    assert_eq!(
        one(&mut s, &format!("SELECT note FROM {first} WHERE id = 4")),
        "n4"
    );
    assert!(s.execute(&format!("SELECT remark FROM {first}")).is_err());
    // Rows and columns agree, with deletes (read as rows) and without.
    for sid in [&lines[3][1], &newest[1]] {
        alike(
            &mut s,
            &format!(
                "SELECT region, count(*), sum(id), min(day), max(remark) FROM {} \
                 WHERE id > 2 GROUP BY 1 ORDER BY 1",
                read(&format!(", snapshot_id => '{sid}'"))
            ),
        );
    }
    // As of a time: after the last, the newest; before the first, none.
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM {}",
                read(", as_of => '2999-01-01 00:00:00+00'")
            )
        ),
        newest[4].split(',').count().to_string()
    );
    let e = s
        .execute(&format!(
            "SELECT * FROM {}",
            read(", as_of => '2001-01-01 00:00:00+00'")
        ))
        .unwrap_err();
    assert_eq!(e.code, "42704", "{e}");
    // The files where the metadata says they are: gone.
    assert!(
        s.execute(&format!("SELECT count(*) FROM read_iceberg('{root}')"))
            .is_err()
    );
    // As a foreign table.
    s.execute("CREATE SERVER ice FOREIGN DATA WRAPPER iceberg")
        .unwrap();
    s.execute(&format!(
        "CREATE FOREIGN TABLE sales_ice SERVER ice OPTIONS (location '{root}', moved_paths 'true')"
    ))
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, type FROM nc_catalog.foreign_columns \
             WHERE table_name = 'sales_ice' ORDER BY position"
        ),
        vec![
            vec!["id", "bigint"],
            vec!["region", "text"],
            vec!["amount", "double precision"],
            vec!["day", "date"],
            vec!["remark", "text"],
            vec!["extra", "bigint"]
        ]
    );
    // Files a partition or the bounds rule out are not opened: their
    // data gone, the reads not needing them still answer.
    let d = Dir::new("iceberg");
    let copy = d.0.join("sales");
    copy_dir(Path::new(&root), &copy);
    let copy_s = copy.to_string_lossy().replace('\\', "/");
    for f in std::fs::read_dir(copy.join("data/region=us")).unwrap() {
        std::fs::remove_file(f.unwrap().path()).unwrap();
    }
    let ids: Vec<i64> = newest[4].split(',').map(|i| i.parse().unwrap()).collect();
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_iceberg('{copy_s}', moved_paths => 'true') \
                 WHERE region IN ('eu', 'ap')"
            )
        ),
        ids.iter()
            .filter(|i| *i % 4 == 0 || *i % 4 == 2)
            .count()
            .to_string()
    );
    // Only the last append's files hold ids from 60: the others removed.
    for region in ["eu", "ap", "__HIVE_DEFAULT_PARTITION__", "null"] {
        let Ok(dir) = std::fs::read_dir(copy.join(format!("data/region={region}"))) else {
            continue;
        };
        for f in dir {
            let p = f.unwrap().path();
            let name = p.to_string_lossy().replace('\\', "/");
            if p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("delete-")
            {
                continue;
            }
            let max: i64 = one(
                &mut s,
                &format!(
                    "SELECT max(id) FROM read_parquet('{name}', hive_partitioning => 'false')"
                ),
            )
            .parse()
            .unwrap();
            if max < 60 {
                std::fs::remove_file(&p).unwrap();
            }
        }
    }
    assert_eq!(
        one(
            &mut s,
            &format!(
                "SELECT count(*) FROM read_iceberg('{copy_s}', moved_paths => 'true', \
                 snapshot_id => '{}') WHERE id >= 60 AND region <> 'us'",
                lines[3][1]
            )
        ),
        "6"
    );
    // Through a REST catalog: its prefix, the table's metadata, the
    // secret as a bearer token.
    let meta_dir = Path::new(&root).join("metadata");
    let mut metas: Vec<String> = std::fs::read_dir(&meta_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".metadata.json"))
        .collect();
    metas.sort();
    let meta_file = format!("{root}/metadata/{}", metas.last().unwrap());
    let meta_text = std::fs::read_to_string(&meta_file).unwrap();
    let (port, asked) = api(move |t, h| {
        let authorized = h
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer tok9");
        if !authorized {
            return (
                401,
                vec![],
                "{\"error\": {\"message\": \"no\"}}".to_string(),
            );
        }
        match t {
            "/v1/config?warehouse=lake" => (
                200,
                vec![],
                "{\"defaults\": {}, \"overrides\": {\"prefix\": \"p1\"}}".to_string(),
            ),
            "/v1/p1/namespaces/db/tables/sales" => (
                200,
                vec![],
                format!("{{\"metadata-location\": \"{meta_file}\", \"metadata\": {meta_text}}}"),
            ),
            _ => (404, vec![], "{}".to_string()),
        }
    });
    nucleus_sql::ext::secrets::set_keyring(Some(Arc::new(nucleus_sql::ext::secrets::StaticKey(
        [5; 32],
    ))));
    s.execute("CREATE SECRET catalog_token VALUE 'tok9'")
        .unwrap();
    s.execute(&format!(
        "CREATE SERVER rest_ice FOREIGN DATA WRAPPER iceberg OPTIONS \
         (catalog_uri 'http://127.0.0.1:{port}', warehouse 'lake', secret 'catalog_token', \
          moved_paths 'true')"
    ))
    .unwrap();
    s.execute("CREATE FOREIGN TABLE sales_rest SERVER rest_ice OPTIONS (table 'db.sales')")
        .unwrap();
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM sales_rest"),
        newest[4].split(',').count().to_string()
    );
    assert_eq!(
        targets(&asked)[..2],
        [
            "/v1/config?warehouse=lake",
            "/v1/p1/namespaces/db/tables/sales"
        ]
    );
    s.execute("CREATE FOREIGN TABLE nothing SERVER rest_ice OPTIONS (table 'db.none')")
        .unwrap_err();
}

/// What a test server was asked: method, target, headers, body.
type Seen = Arc<std::sync::Mutex<Vec<(String, String, Vec<(String, String)>, String)>>>;

/// A server answering each request (its body read) by `answer`: the
/// status, headers (a `Content-Type` of its own, else JSON's) and body.
fn serve_bodies(
    answer: impl Fn(&str, &str, &[(String, String)], &str) -> (u16, Vec<(String, String)>, String)
    + Send
    + 'static,
) -> (u16, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for _ in 0..500 {
            let Ok((mut c, _)) = l.accept() else { return };
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break req.len(),
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_string();
            let mut lines = head.split("\r\n");
            let first: Vec<String> = lines
                .next()
                .unwrap_or("")
                .split(' ')
                .map(str::to_string)
                .collect();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let len: usize = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            while req.len() < head_end + len {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let body = String::from_utf8_lossy(&req[head_end..]).to_string();
            let (method, target) = (
                first.first().cloned().unwrap_or_default(),
                first.get(1).cloned().unwrap_or_default(),
            );
            log.lock().unwrap().push((
                method.clone(),
                target.clone(),
                headers.clone(),
                body.clone(),
            ));
            let (status, extra, out_body) = answer(&method, &target, &headers, &body);
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                out_body.len()
            );
            if !extra
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                out.push_str("Content-Type: application/json\r\n");
            }
            for (k, v) in extra {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&out_body);
            let _ = c.write_all(out.as_bytes());
        }
    });
    (port, seen)
}

#[test]
fn http_json_retries_posts_and_keeps_answers() {
    let mut s = session();
    let flaky = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let f = flaky.clone();
    let (port, seen) = serve_bodies(move |method, target, _, body| {
        let ok = |b: &str| (200, vec![], b.to_string());
        match (method, target) {
            // Twice unavailable, then the items.
            ("GET", "/flaky") => {
                if f.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                    (503, vec![("Retry-After".into(), "0".into())], "{}".into())
                } else {
                    ok("[{\"id\": 1}, {\"id\": 2}]")
                }
            }
            ("GET", "/busy") => (
                429,
                vec![("Retry-After".into(), "3600".into())],
                "{}".into(),
            ),
            ("GET", "/down") => (503, vec![], "{}".into()),
            ("GET", "/broken") => (500, vec![], "{}".into()),
            ("GET", "/past") => {
                if f.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    .is_multiple_of(2)
                {
                    (
                        503,
                        vec![("Retry-After".into(), "Sun, 06 Nov 1994 08:49:37 GMT".into())],
                        "{}".into(),
                    )
                } else {
                    ok("[{\"id\": 7}]")
                }
            }
            ("GET", t) if t.starts_with("/kept") => ok("[{\"id\": 5}]"),
            // A search API: the query and the cursor in the body.
            ("POST", "/search") => {
                let q = body
                    .split("\"q\": \"")
                    .nth(1)
                    .and_then(|r| r.split('"').next());
                let after = body.contains("\"after\": \"c2\"");
                match (q, after) {
                    (Some(q), false) => ok(&format!(
                        "{{\"items\": [{{\"id\": 1, \"q\": \"{q}\"}}], \"next\": \"c2\"}}"
                    )),
                    (Some(q), true) => ok(&format!(
                        "{{\"items\": [{{\"id\": 2, \"q\": \"{q}\"}}], \"next\": null}}"
                    )),
                    _ => (400, vec![], "{}".into()),
                }
            }
            _ => (404, vec![], "{}".into()),
        }
    });
    let base = format!("http://127.0.0.1:{port}");
    let count = |seen: &Seen, t: &str| seen.lock().unwrap().iter().filter(|r| r.1 == t).count();
    // Asked again after its Retry-After.
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT sum(id) FROM read_http_json('{base}/flaky', columns => 'id bigint')")
        ),
        "3"
    );
    assert_eq!(count(&seen, "/flaky"), 3);
    // A date past: no wait.
    flaky.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        one(
            &mut s,
            &format!("SELECT sum(id) FROM read_http_json('{base}/past', columns => 'id bigint')")
        ),
        "7"
    );
    // A wait longer than allowed: at once, saying so.
    let started = std::time::Instant::now();
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/busy', columns => 'id bigint')"
        ))
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5), "{e}");
    assert!(e.message.contains("HTTP 429"), "{e}");
    assert!(
        e.hint
            .as_deref()
            .unwrap_or("")
            .contains("retry_max_wait_ms"),
        "{e:?}"
    );
    // Retries spent: the error and how often it was asked; 500 not asked
    // again.
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/down', columns => 'id bigint', retries => '1', \
             retry_max_wait_ms => '2000')"
        ))
        .unwrap_err();
    assert!(
        e.hint.as_deref().unwrap_or("").contains("asked 2 times"),
        "{e:?}"
    );
    assert_eq!(count(&seen, "/down"), 2);
    assert!(
        s.execute(&format!(
            "SELECT * FROM read_http_json('{base}/broken', columns => 'id bigint')"
        ))
        .is_err()
    );
    assert_eq!(count(&seen, "/broken"), 1);
    // POST: key columns and the cursor in the body, not the query.
    s.execute(&format!(
        "CREATE SERVER search FOREIGN DATA WRAPPER http_json OPTIONS (base_url '{base}')"
    ))
    .unwrap();
    s.execute(
        "CREATE FOREIGN TABLE found (id bigint, q text) SERVER search OPTIONS (url '/search', \
         method 'POST', body '{\"q\": {q}, \"after\": {cursor}}', params 'q', \
         pagination 'cursor', next_path 'next', path 'items')",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT id, q FROM found WHERE q IN ('x', 'y') ORDER BY q, id"
        ),
        vec![
            vec!["1", "x"],
            vec!["2", "x"],
            vec!["1", "y"],
            vec!["2", "y"]
        ]
    );
    let posts: Vec<(String, String)> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.0 == "POST")
        .map(|r| (r.1.clone(), r.3.clone()))
        .collect();
    assert_eq!(
        posts,
        vec![
            (
                "/search".to_string(),
                "{\"q\": \"x\", \"after\": null}".to_string()
            ),
            (
                "/search".to_string(),
                "{\"q\": \"x\", \"after\": \"c2\"}".to_string()
            ),
            (
                "/search".to_string(),
                "{\"q\": \"y\", \"after\": null}".to_string()
            ),
            (
                "/search".to_string(),
                "{\"q\": \"y\", \"after\": \"c2\"}".to_string()
            ),
        ]
    );
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/search', body => '{{\"a\": 1}}')"
        ))
        .unwrap_err();
    assert_eq!(e.code, "22023", "{e}");
    let e = s
        .execute(&format!(
            "SELECT * FROM read_http_json('{base}/search', method => 'POST', body => '{{\"a\": {{nope}}}}')"
        ))
        .unwrap_err();
    assert!(e.message.contains("{nope}"), "{e}");
    // Answers kept: asked once while kept, again after.
    let q = format!(
        "SELECT id FROM read_http_json('{base}/kept1', columns => 'id bigint', cache_ttl_ms => '60000')"
    );
    assert_eq!(one(&mut s, &q), "5");
    assert_eq!(one(&mut s, &q), "5");
    assert_eq!(count(&seen, "/kept1"), 1);
    let q = format!(
        "SELECT id FROM read_http_json('{base}/kept2', columns => 'id bigint', cache_ttl_ms => '30')"
    );
    assert_eq!(one(&mut s, &q), "5");
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(one(&mut s, &q), "5");
    assert_eq!(count(&seen, "/kept2"), 2);
}

#[test]
fn mcp_tools_as_tables() {
    let mut s = session();
    let (port, seen) = serve_bodies(move |method, _, headers, body| {
        let header = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        if method == "DELETE" {
            return (200, vec![], String::new());
        }
        let id = body
            .split("\"id\":")
            .nth(1)
            .map(|r| {
                r.trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .unwrap_or_default();
        let answer =
            |result: String| format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}");
        if body.contains("\"method\":\"initialize\"") {
            return (
                200,
                vec![("Mcp-Session-Id".into(), "s-1".into())],
                answer(
                    "{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{\"tools\":{}},\
                     \"serverInfo\":{\"name\":\"t\",\"version\":\"1\"}}"
                        .into(),
                ),
            );
        }
        // Every later request in the session.
        if header("mcp-session-id").as_deref() != Some("s-1") {
            return (400, vec![], "{}".into());
        }
        if body.contains("notifications/initialized") {
            return (202, vec![], String::new());
        }
        if body.contains("\"method\":\"tools/list\"") {
            // Two pages, as server-sent events.
            let result = if body.contains("\"cursor\":\"p2\"") {
                "{\"tools\":[{\"name\":\"wipe\",\"description\":\"Deletes everything\",\
                 \"inputSchema\":{\"type\":\"object\"}}]}"
            } else {
                "{\"tools\":[{\"name\":\"forecast\",\"title\":\"Forecast\",\
                 \"inputSchema\":{\"type\":\"object\",\"properties\":{\"city\":{\"type\":\"string\"}}},\
                 \"annotations\":{\"readOnlyHint\":true}}],\"nextCursor\":\"p2\"}"
            };
            return (
                200,
                vec![("Content-Type".into(), "text/event-stream".into())],
                format!(
                    ": ping\n\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\n\n\
                     event: message\ndata: {}\n\n",
                    answer(result.into())
                ),
            );
        }
        if body.contains("\"name\":\"forecast\"") {
            let city = body
                .split("\"city\":\"")
                .nth(1)
                .and_then(|r| r.split('"').next())
                .unwrap_or("Pécs")
                .to_string();
            if city == "Atlantis" {
                return (
                    200,
                    vec![],
                    answer(
                        "{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"no such city\"}]}"
                            .into(),
                    ),
                );
            }
            let temp = city.len() as f64 + 0.5;
            return (
                200,
                vec![],
                answer(format!(
                    "{{\"content\":[{{\"type\":\"text\",\"text\":\"…\"}}],\
                     \"structuredContent\":{{\"temp\":{temp},\"sky\":\"clear\"}}}}"
                )),
            );
        }
        (200, vec![], answer("{\"content\":[]}".into()))
    });
    let url = format!("http://127.0.0.1:{port}/mcp");
    // The tools, every page.
    assert_eq!(
        rows(
            &mut s,
            &format!("SELECT name, title, read_only FROM read_mcp('{url}') ORDER BY name")
        ),
        vec![
            vec!["forecast", "Forecast", "t"],
            vec!["wipe", "NULL", "NULL"]
        ]
    );
    // A read-only tool's columns sampled by calling it.
    assert_eq!(
        rows(
            &mut s,
            &format!(
                "SELECT temp, sky FROM read_mcp('{url}', tool => 'forecast', \
                 arguments => '{{\"city\": \"Pécs\"}}')"
            )
        ),
        vec![vec!["5.5", "clear"]]
    );
    // Another tool is not called to learn its columns.
    let e = s
        .execute(&format!("SELECT * FROM read_mcp('{url}', tool => 'wipe')"))
        .unwrap_err();
    assert_eq!(e.code, "42P10", "{e}");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.3.contains("\"name\":\"wipe\"")),
        "wipe was called"
    );
    // Key columns as arguments, a call a value; the value filled in.
    s.execute(&format!(
        "CREATE SERVER tools FOREIGN DATA WRAPPER mcp OPTIONS (url '{url}')"
    ))
    .unwrap();
    s.execute(
        "CREATE FOREIGN TABLE weather (city text, temp float, sky text) SERVER tools \
         OPTIONS (tool 'forecast', params 'city')",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut s,
            "SELECT city, temp, sky FROM weather WHERE city IN ('Wien', 'Budapest') ORDER BY city"
        ),
        vec![
            vec!["Budapest", "8.5", "clear"],
            vec!["Wien", "4.5", "clear"]
        ]
    );
    let e = s.execute("SELECT * FROM weather").unwrap_err();
    assert_eq!(e.code, "42P10", "{e}");
    // A tool's error result.
    let e = s
        .execute("SELECT * FROM weather WHERE city = 'Atlantis'")
        .unwrap_err();
    assert!(e.message.contains("no such city"), "{e}");
    // Each session ended.
    let deletes = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.0 == "DELETE")
        .count();
    assert!(deletes >= 4, "{deletes}");
}
