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
