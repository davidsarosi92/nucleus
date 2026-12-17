// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What file sources read from S3 (PLAN.md §M24), against a stand-in
//! store on 127.0.0.1: byte ranges (`Range` signed, `If-Match`), `HEAD`,
//! and ListObjectsV2 in pages — each request's signature checked over
//! the headers it says it signed.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nucleus_s3::{Object, S3, sign};

const KEY_ID: &str = "test-key";
const SECRET: &str = "test-secret";
const ETAG: &str = "\"9b2cf535f27731c974343645a3985328\"";

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn object() -> Vec<u8> {
    (0..1000u32).map(|i| (i * 7 % 256) as u8).collect()
}

/// The canned listing: keys under `files/`, a page `max-keys` long.
const KEYS: [(&str, u64); 5] = [
    ("files/data/2026/a.parquet", 1000),
    ("files/data/2026/b.parquet", 2000),
    ("files/data/2026/c&d.csv", 30),
    ("files/data/2027/e.parquet", 4000),
    ("files/other/f", 5),
];

/// What the store saw: each request's line and signed headers.
type Log = Arc<Mutex<Vec<(String, String)>>>;

fn answer(c: &mut TcpStream, log: &Log) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        match c.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap().split(' ');
    let (method, target) = (first.next().unwrap(), first.next().unwrap());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    let header = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let params: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap();
            (decode(k), decode(v))
        })
        .collect();
    let q: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // The signature over the headers it names.
    let auth = header("authorization").unwrap_or_default();
    let names = auth
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .unwrap_or("")
        .to_string();
    let values: Vec<(String, String)> = names
        .split(';')
        .filter(|n| *n != "host")
        .map(|n| (n.to_string(), header(n).unwrap_or_default()))
        .collect();
    let signed: Vec<(&str, &str)> = values
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let want = sign(
        method,
        &header("host").unwrap(),
        path,
        &q,
        &signed,
        &header("x-amz-content-sha256").unwrap_or_default(),
        "us-east-1",
        KEY_ID,
        SECRET,
    );
    log.lock()
        .unwrap()
        .push((format!("{method} {target}"), names));
    let reply = |c: &mut TcpStream, status: &str, extra: &str, body: &[u8]| {
        let _ = write!(
            c,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        if method != "HEAD" {
            let _ = c.write_all(body);
        }
    };
    if auth != want {
        reply(
            c,
            "403 Forbidden",
            "",
            b"<Error><Code>SignatureDoesNotMatch</Code></Error>",
        );
        return;
    }
    let key = decode(path.strip_prefix("/bkt/").unwrap_or(""));
    if key.is_empty() {
        // ListObjectsV2.
        let p = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(p("list-type").as_deref(), Some("2"));
        let prefix = p("prefix").unwrap_or_default();
        let max: usize = p("max-keys").map_or(1000, |m| m.parse().unwrap());
        let from: usize =
            p("continuation-token").map_or(0, |t| t.trim_start_matches("tok-").parse().unwrap());
        let all: Vec<_> = KEYS
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .collect();
        let page: Vec<_> = all.iter().skip(from).take(max).collect();
        let more = from + page.len() < all.len();
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bkt</Name><Prefix>{prefix}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{max}</MaxKeys><IsTruncated>{more}</IsTruncated>",
            page.len()
        );
        if let Some(t) = p("continuation-token") {
            xml += &format!("<ContinuationToken>{t}</ContinuationToken>");
        }
        for (k, size) in &page {
            xml += &format!(
                "<Contents><Key>{}</Key><LastModified>2026-12-15T10:00:00.000Z</LastModified><ETag>&quot;e-{size}&quot;</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                k.replace('&', "&amp;")
            );
        }
        if more {
            xml += &format!(
                "<NextContinuationToken>tok-{}</NextContinuationToken>",
                from + page.len()
            );
        }
        xml += "</ListBucketResult>";
        reply(
            c,
            "200 OK",
            "Content-Type: application/xml\r\n",
            xml.as_bytes(),
        );
        return;
    }
    if key != "files/data/2026/a.parquet" {
        reply(
            c,
            "404 Not Found",
            "",
            b"<Error><Code>NoSuchKey</Code></Error>",
        );
        return;
    }
    let data = object();
    let meta = format!(
        "ETag: {ETAG}\r\nLast-Modified: Tue, 15 Dec 2026 10:00:00 GMT\r\nAccept-Ranges: bytes\r\n"
    );
    if header("if-match").is_some_and(|m| m != ETAG) {
        reply(
            c,
            "412 Precondition Failed",
            "",
            b"<Error><Code>PreconditionFailed</Code></Error>",
        );
        return;
    }
    match header("range")
        .as_deref()
        .and_then(|r| r.strip_prefix("bytes="))
    {
        Some(spec) if method == "GET" => {
            let (a, b) = spec.split_once('-').unwrap();
            let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
            if a >= data.len() {
                reply(
                    c,
                    "416 Requested Range Not Satisfiable",
                    &format!("Content-Range: bytes */{}\r\n", data.len()),
                    b"<Error><Code>InvalidRange</Code></Error>",
                );
                return;
            }
            let b = b.min(data.len() - 1);
            reply(
                c,
                "206 Partial Content",
                &format!("{meta}Content-Range: bytes {a}-{b}/{}\r\n", data.len()),
                &data[a..=b],
            );
        }
        _ => reply(c, "200 OK", &meta, &data),
    }
}

/// The store, for `SERVE_FOR` at most: its address and log.
fn store() -> (String, Log) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    let log: Log = Arc::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            match l.accept() {
                Ok((mut c, _)) => {
                    c.set_nonblocking(false).unwrap();
                    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    c.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    answer(&mut c, &seen);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    (addr, log)
}

fn open(endpoint: &str) -> S3 {
    S3::new("s3://bkt/files", |k| match k {
        "AWS_ACCESS_KEY_ID" => Some(KEY_ID.into()),
        "AWS_SECRET_ACCESS_KEY" => Some(SECRET.into()),
        "AWS_ENDPOINT_URL_S3" => Some(endpoint.to_string()),
        _ => None,
    })
    .unwrap()
}

#[test]
fn ranges_read_and_signed() {
    let (addr, log) = store();
    let s = open(&addr);
    let d = object();
    let key = "data/2026/a.parquet";
    assert_eq!(s.get_range(key, 10, 20).unwrap().unwrap(), &d[10..30]);
    // The Range header was signed.
    let (line, signed) = log.lock().unwrap().last().cloned().unwrap();
    assert_eq!(line, "GET /bkt/files/data/2026/a.parquet");
    assert!(signed.split(';').any(|h| h == "range"), "{signed}");
    // The end: what there is; past it: nothing; no object: None.
    assert_eq!(s.get_range(key, 990, 100).unwrap().unwrap(), &d[990..]);
    assert_eq!(s.get_range(key, 5000, 10).unwrap().unwrap(), b"");
    assert_eq!(s.get_range(key, 0, 0).unwrap().unwrap(), b"");
    assert_eq!(s.get_range("data/none", 0, 10).unwrap(), None);
    // If-Match: the same version, or an error.
    assert_eq!(
        s.get_range_if(key, 0, 4, Some(ETAG)).unwrap().unwrap(),
        &d[..4]
    );
    let (_, signed) = log.lock().unwrap().last().cloned().unwrap();
    assert!(signed.split(';').any(|h| h == "if-match"), "{signed}");
    let e = s.get_range_if(key, 0, 4, Some("\"old\"")).unwrap_err();
    assert!(e.to_string().contains("changed"), "{e}");
    // HEAD.
    assert_eq!(
        s.head(key).unwrap(),
        Some(Object {
            key: key.into(),
            size: 1000,
            etag: ETAG.into(),
            last_modified: "Tue, 15 Dec 2026 10:00:00 GMT".into(),
        })
    );
    assert_eq!(s.head("data/none").unwrap(), None);
    // A wrong secret: refused, said so.
    let bad = S3::new("s3://bkt/files", |k| match k {
        "AWS_ACCESS_KEY_ID" => Some(KEY_ID.into()),
        "AWS_SECRET_ACCESS_KEY" => Some("wrong".into()),
        "AWS_ENDPOINT_URL_S3" => Some(addr.clone()),
        _ => None,
    })
    .unwrap();
    let e = bad.get_range(key, 0, 10).unwrap_err().to_string();
    assert!(e.contains("403 SignatureDoesNotMatch"), "{e}");
}

#[test]
fn listings_in_pages() {
    let (addr, log) = store();
    let s = open(&addr);
    // Two a page under data/: three pages, the keys without the
    // repository's prefix.
    let mut keys = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let p = s.list_objects("data/", token.as_deref(), Some(2)).unwrap();
        pages += 1;
        keys.extend(p.objects.iter().map(|o| (o.key.clone(), o.size)));
        if pages == 1 {
            assert_eq!(
                p.objects[0],
                Object {
                    key: "data/2026/a.parquet".into(),
                    size: 1000,
                    etag: "\"e-1000\"".into(),
                    last_modified: "2026-12-15T10:00:00.000Z".into(),
                }
            );
        }
        token = p.next;
        if token.is_none() {
            break;
        }
        assert!(pages < 10);
    }
    assert_eq!(pages, 2);
    assert_eq!(
        keys,
        [
            ("data/2026/a.parquet".to_string(), 1000),
            ("data/2026/b.parquet".to_string(), 2000),
            ("data/2026/c&d.csv".to_string(), 30),
            ("data/2027/e.parquet".to_string(), 4000),
        ]
    );
    let lines: Vec<String> = log.lock().unwrap().iter().map(|(l, _)| l.clone()).collect();
    assert!(
        lines[0].contains("list-type=2") && lines[0].contains("max-keys=2"),
        "{lines:?}"
    );
    assert!(lines[0].contains("prefix=files%2Fdata%2F"), "{lines:?}");
    assert!(lines[1].contains("continuation-token=tok-2"), "{lines:?}");
    // Without max-keys: one page.
    let p = s.list_objects("", None, None).unwrap();
    assert_eq!((p.objects.len(), p.next), (5, None));
    assert_eq!(p.objects[4].key, "other/f");
}
