// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Files as foreign tables (PLAN.md §M24 X3–X5, X10): the `csv`, `ndjson`,
//! `json` and `parquet` connectors, over local files, HTTP(S) and S3 — and
//! `http_json` ([`HttpJson`]), a paged HTTP JSON API's items.
//!
//! A location is a path (`/data/orders.csv`, `file:///data/…`), an
//! `https://` URL or an `s3://bucket/key`; a `*` or `?` in any part of
//! its path, or `**` (any run of directories), names every file it
//! matches (a directory tree's, an S3 prefix's), read in name order with
//! the first one's columns — and, by `listed`, the `key=value` parts of
//! their directories as columns (hive partitioning) and their names.  `.gz` and `.zst` files are
//! decompressed (CSV, NDJSON, JSON).
//!
//! Each connector filters its rows itself — a condition it is offered is
//! checked on the values it reads, before a row is made — so it bids every
//! one exact, and a `LIMIT` reaches it: `WHERE id = 7 LIMIT 1` stops
//! reading at the first match.  Parquet first skips what a row group's
//! statistics and Bloom filters rule out, and reads only the columns
//! asked.

use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;

use nucleus_sql::ext::foreign::{
    Columns, Conjunct, Connector, Context, Location, Op, Options, Part, Policy, Request, Rows,
    SourceColumn, Support, matches, may_match, select,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, Sel, Value, Vector, VectorBuilder};

use crate::ByteSource;

mod delta;
mod hf;
mod http_json;
mod iceberg;
mod listed;
mod mcp;

pub use delta::Delta;
pub use http_json::HttpJson;
pub use iceberg::Iceberg;
pub use mcp::Mcp;

/// The most bytes a compressed file or a JSON document is read into
/// memory with.
const WHOLE_LIMIT: u64 = 1 << 30;
/// Rows read to infer a CSV's or an NDJSON file's column types.
const SAMPLE_ROWS: usize = 1000;
/// Bytes read at a time from a remote file.
const CHUNK: usize = 1 << 20;

fn io(what: &str, e: impl std::fmt::Display) -> Error {
    Error::io(format!("{what}: {e}"))
}

fn bad(e: crate::Error) -> Error {
    match e {
        crate::Error::Unsupported(m) => Error::feature(m),
        e => Error::io(e.to_string()),
    }
}

// ---------------------------------------------------------------------
// Where bytes come from
// ---------------------------------------------------------------------

/// How a location is reached, decided once per read.
#[derive(Clone)]
struct Access {
    policy: Policy,
    secret: Option<String>,
    options: Vec<(String, String)>,
    timeout: std::time::Duration,
}

impl Access {
    fn new(cx: &Context, o: &Options) -> Access {
        let timeout = o
            .number("timeout_ms", 1..=86_400_000)
            .ok()
            .flatten()
            .map(std::time::Duration::from_millis)
            .unwrap_or(std::time::Duration::from_secs(30));
        let timeout = cx.time_left().map_or(timeout, |t| t.min(timeout));
        Access {
            policy: cx.policy(),
            secret: cx.secret().map(|s| s.expose().to_string()),
            options: o.0.clone(),
            timeout,
        }
    }

    fn option(&self, k: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }

    /// The files `location` names: itself, or those its pattern matches —
    /// a `*` or `?` in any part of its path, `**` any run of directories
    /// (none among them) — in name order.
    fn expand(&self, location: &str) -> Result<Vec<String>> {
        let names = self.list(location)?;
        if names.is_empty() {
            return Err(Error::undefined_object(format!(
                "no file matches {location}"
            )));
        }
        Ok(names)
    }

    /// The files `location` names, as [`Access::expand`] — none when its
    /// pattern matches none.
    fn list(&self, location: &str) -> Result<Vec<String>> {
        if let Some(h) = hf::Hf::parse(location) {
            let names = hf::expand(self, location, &h?)?;
            for n in &names {
                self.policy.check(&location_of(n))?;
            }
            return Ok(names);
        }
        // Where the path starts: after a URL's host or bucket.
        let start = match location.find("://") {
            Some(i) if location.starts_with("file://") => i + 3,
            Some(i) => location[i + 3..]
                .find('/')
                .map_or(location.len(), |j| i + 3 + j + 1),
            None => 0,
        };
        let parts: Vec<&str> = location[start..].split('/').collect();
        let Some(first) = parts.iter().position(|p| p.contains(['*', '?'])) else {
            return Ok(vec![location.to_string()]);
        };
        if location.starts_with("https://") || location.starts_with("http://") {
            return Err(Error::feature(
                "a pattern in a URL (an HTTP server lists no files)",
            ));
        }
        let pattern = &parts[first..];
        // The directory before the first part with a wildcard.
        let fixed = parts[..first].join("/");
        let root = format!("{}{fixed}", &location[..start]);
        let mut names: Vec<String> = if location.starts_with("s3://") {
            let root = root.trim_end_matches('/');
            let s3 = self.s3(root)?;
            // The keys below the root's (a bucket's keys, its name left
            // out), matched part by part.
            let (bucket, below) = split_s3(root);
            let below = if below.is_empty() {
                below
            } else {
                format!("{below}/")
            };
            let mut out = Vec::new();
            let mut next = None;
            for _ in 0..10_000 {
                let page = s3
                    .list_objects(&below, next.as_deref(), None)
                    .map_err(|e| io(location, e))?;
                out.extend(page.objects.into_iter().filter_map(|o| {
                    let rel = o.key.strip_prefix(below.as_str())?;
                    let parts: Vec<&str> = rel.split('/').collect();
                    (!rel.ends_with('/') && glob_path(pattern, &parts))
                        .then(|| format!("{bucket}/{}", o.key))
                }));
                match page.next {
                    Some(n) => next = Some(n),
                    None => break,
                }
            }
            out
        } else {
            // "*.csv": the current directory's ("./a.csv"); "/*.csv": the
            // root's.
            let (dir, shown) = match fixed.as_str() {
                "" if first > 0 => ("/".to_string(), root.trim_end_matches('/').to_string()),
                "" => (".".to_string(), format!("{root}.")),
                _ => (fixed.clone(), root.clone()),
            };
            let mut rel = Vec::new();
            let mut seen = 0;
            walk(
                std::path::Path::new(&dir),
                "",
                pattern,
                &mut rel,
                &mut seen,
                location,
            )?;
            rel.into_iter().map(|r| format!("{shown}/{r}")).collect()
        };
        names.sort();
        names.dedup();
        for n in &names {
            self.policy.check(&location_of(n))?;
        }
        Ok(names)
    }

    fn s3(&self, url: &str) -> Result<nucleus_s3::S3> {
        let (bucket_url, _) = split_s3(url);
        let opt = |k: &str| self.option(k).map(str::to_string);
        let secret = self.secret.clone();
        let admin = self.policy.admin();
        nucleus_s3::S3::new(&bucket_url, |name| match name {
            "AWS_ACCESS_KEY_ID" => opt("access_key_id").or_else(|| env(admin, name)),
            "AWS_SECRET_ACCESS_KEY" => secret.clone().or_else(|| env(admin, name)),
            "AWS_SESSION_TOKEN" => env(admin, name),
            "AWS_REGION" | "AWS_DEFAULT_REGION" => opt("region").or_else(|| env(admin, name)),
            "AWS_ENDPOINT_URL" | "AWS_ENDPOINT_URL_S3" => {
                opt("endpoint").or_else(|| env(admin, name))
            }
            _ => None,
        })
        .map_err(|e| Error::invalid_parameter(e.to_string()))
    }

    /// The bytes of `location`.
    fn open(&self, location: &str) -> Result<Arc<dyn ByteSource>> {
        self.policy.check(&location_of(location))?;
        if let Some(h) = hf::Hf::parse(location) {
            let h = h?;
            return Ok(Arc::new(HttpSource::open(
                self.clone(),
                &h.url(self, &h.path),
            )?));
        }
        if location.starts_with("s3://") {
            let s3 = self.s3(location)?;
            let (_, key) = split_s3(location);
            let head = s3
                .head(&key)
                .map_err(|e| io(location, e))?
                .ok_or_else(|| Error::undefined_object(format!("{location} does not exist")))?;
            return Ok(Arc::new(S3Source {
                s3,
                key,
                len: head.size,
                etag: head.etag,
                name: location.to_string(),
            }));
        }
        if location.starts_with("https://") || location.starts_with("http://") {
            return Ok(Arc::new(HttpSource::open(self.clone(), location)?));
        }
        let path = location.strip_prefix("file://").unwrap_or(location);
        crate::FileSource::open(path)
            .map(|f| Arc::new(f) as Arc<dyn ByteSource>)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    Error::undefined_object(format!("{location} does not exist"))
                }
                _ => io(location, e),
            })
    }
}

/// The server's own credentials (its environment) for an administrator
/// only: anyone else names theirs, so the server's are never theirs.
fn env(admin: bool, name: &str) -> Option<String> {
    if admin {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    } else {
        None
    }
}

fn split_s3(url: &str) -> (String, String) {
    let rest = url.strip_prefix("s3://").unwrap_or(url);
    let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    (format!("s3://{bucket}"), key.to_string())
}

/// A location as the database's lists see it.
pub(crate) fn location_of(l: &str) -> Location {
    if l.contains("://") && !l.starts_with("file://") {
        Location::Url(l.to_string())
    } else {
        Location::Path(l.strip_prefix("file://").unwrap_or(l).to_string())
    }
}

/// Whether `name` matches `pattern` (`*` any run, `?` one character).
fn glob(pattern: &str, name: &str) -> bool {
    fn at(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => (0..=n.len()).any(|i| at(rest, &n[i..])),
            Some(('?', rest)) => !n.is_empty() && at(rest, &n[1..]),
            Some((c, rest)) => n.first() == Some(c) && at(rest, &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    at(&p, &n)
}

/// The most directory entries a pattern's listing looks at.
const LIST_LIMIT: usize = 1_000_000;

/// Whether a path's parts match a pattern's: each part by [`glob`], a
/// `**` any run of parts (none among them).
fn glob_path(pattern: &[&str], parts: &[&str]) -> bool {
    match pattern.split_first() {
        None => parts.is_empty(),
        Some((&"**", rest)) => (0..=parts.len()).any(|i| glob_path(rest, &parts[i..])),
        Some((p, rest)) => parts
            .split_first()
            .is_some_and(|(n, more)| glob(p, n) && glob_path(rest, more)),
    }
}

/// The files below the local directory `dir` whose path below it
/// matches `pattern`'s parts (as [`glob_path`]), added to `out` as paths
/// below it (`rel`'s).  A directory a link names is not entered by `**`.
fn walk(
    dir: &std::path::Path,
    rel: &str,
    pattern: &[&str],
    out: &mut Vec<String>,
    seen: &mut usize,
    location: &str,
) -> Result<()> {
    let Some((first, rest)) = pattern.split_first() else {
        return Ok(());
    };
    // (name, a directory, a file — what a link names)
    let mut entries = Vec::new();
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        // The first directory missing: the pattern's error; one below
        // it: nothing there.
        Err(e) if !rel.is_empty() && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io(&dir.to_string_lossy(), e)),
    };
    for e in read {
        let e = e.map_err(|e| io(&dir.to_string_lossy(), e))?;
        *seen += 1;
        if *seen > LIST_LIMIT {
            return Err(Error::program_limit(format!(
                "{location} lists more than {LIST_LIMIT} files and directories"
            )));
        }
        let t = e.file_type().map_err(|e| io(&dir.to_string_lossy(), e))?;
        let file = t.is_file() || (t.is_symlink() && e.path().is_file());
        entries.push((
            e.file_name().to_string_lossy().into_owned(),
            t.is_dir(),
            file,
        ));
    }
    let below = |n: &str| {
        if rel.is_empty() {
            n.to_string()
        } else {
            format!("{rel}/{n}")
        }
    };
    if *first == "**" {
        walk(dir, rel, rest, out, seen, location)?;
        for (n, is_dir, _) in &entries {
            if *is_dir {
                walk(&dir.join(n), &below(n), pattern, out, seen, location)?;
            }
        }
    } else if rest.is_empty() {
        out.extend(
            entries
                .iter()
                .filter(|(n, _, file)| *file && glob(first, n))
                .map(|(n, _, _)| below(n)),
        );
    } else {
        for (n, is_dir, _) in &entries {
            if *is_dir && glob(first, n) {
                walk(&dir.join(n), &below(n), rest, out, seen, location)?;
            }
        }
    }
    Ok(())
}

struct S3Source {
    s3: nucleus_s3::S3,
    key: String,
    len: u64,
    etag: String,
    name: String,
}

impl ByteSource for S3Source {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.len)
    }

    fn version(&self) -> Option<String> {
        (!self.etag.is_empty()).then(|| format!("{}:{}", self.len, self.etag))
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let len = len.min(self.len.saturating_sub(offset) as usize);
        if len == 0 {
            return Ok(Vec::new());
        }
        let etag = (!self.etag.is_empty()).then_some(self.etag.as_str());
        self.s3
            .get_range_if(&self.key, offset, len as u64, etag)?
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{} is gone", self.name),
                )
            })
    }
}

/// A file over HTTP(S), read by ranges, its version (`ETag`) held: a
/// file changed while it is read is an error, not a mix.
struct HttpSource {
    access: Access,
    url: String,
    len: u64,
    etag: Option<String>,
}

impl HttpSource {
    fn open(access: Access, url: &str) -> Result<HttpSource> {
        let meta = http(&access, url, nucleus_http::head)?;
        if meta.status == 404 {
            return Err(Error::undefined_object(format!("{url} does not exist")));
        }
        if !(200..300).contains(&meta.status) {
            return Err(Error::io(format!("{url}: HTTP {}", meta.status)));
        }
        Ok(HttpSource {
            len: meta.content_length().unwrap_or(0),
            etag: meta.etag().map(str::to_string),
            url: meta.url.clone(),
            access,
        })
    }
}

/// Calls `f` with a request for `url` and options that check each
/// redirect against the database's lists and refuse private addresses
/// unless the reader may reach them.
fn http<T>(
    access: &Access,
    url: &str,
    f: impl FnOnce(
        &nucleus_http::Request,
        &nucleus_http::Options,
    ) -> std::result::Result<T, nucleus_http::Error>,
) -> Result<T> {
    let auth;
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(s) = &access.secret {
        auth = format!("Bearer {s}");
        headers.push(("Authorization", auth.as_str()));
    }
    let policy = access.policy.clone();
    let approve = move |u: &nucleus_http::Url| -> std::result::Result<(), String> {
        policy
            .check(&Location::Url(u.to_string()))
            .map_err(|e| e.message)
    };
    let private = access.policy.private_addresses(url);
    let allow_all = |_: std::net::IpAddr| true;
    let options = nucleus_http::Options {
        redirects: 5,
        approve: Some(&approve),
        public_only: !private,
        allow: if private { Some(&allow_all) } else { None },
    };
    let request = nucleus_http::Request {
        method: "GET",
        url,
        headers: &headers,
        timeout: access.timeout,
        total: Some(access.timeout * 4),
        limit: WHOLE_LIMIT as usize,
        ..Default::default()
    };
    f(&request, &options).map_err(|e| io(url, e))
}

impl ByteSource for HttpSource {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.len)
    }

    fn version(&self) -> Option<String> {
        self.etag.as_ref().map(|e| format!("{}:{e}", self.len))
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let len = len.min(self.len.saturating_sub(offset) as usize);
        if len == 0 {
            return Ok(Vec::new());
        }
        let range = nucleus_http::Range::Span(offset, offset + len as u64 - 1);
        let got = http(&self.access, &self.url, |r, o| {
            nucleus_http::get_range(r, range, self.etag.as_deref(), o)
        })
        .map_err(|e| std::io::Error::other(e.message))?;
        if !(200..300).contains(&got.meta.status) {
            return Err(std::io::Error::other(format!(
                "{}: HTTP {}",
                self.url, got.meta.status
            )));
        }
        Ok(got.body)
    }
}

/// A source read from the start, a chunk at a time.
struct Sequential {
    source: Arc<dyn ByteSource>,
    at: u64,
    len: u64,
}

impl Read for Sequential {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.at >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(CHUNK).min((self.len - self.at) as usize);
        let got = self.source.read_at(self.at, want)?;
        if got.is_empty() {
            return Ok(0);
        }
        buf[..got.len()].copy_from_slice(&got);
        self.at += got.len() as u64;
        Ok(got.len())
    }
}

/// A file's bytes as a reader: decompressed by its extension (or the
/// `compression` option: `gzip`, `zstd`, `none`).
fn reader(access: &Access, location: &str) -> Result<Box<dyn BufRead + Send>> {
    let source = access.open(location)?;
    let len = source.len().map_err(|e| io(location, e))?;
    let lower = location.to_ascii_lowercase();
    let compression = match access.option("compression") {
        Some(c) => c.to_ascii_lowercase(),
        None if lower.ends_with(".gz") => "gzip".into(),
        None if lower.ends_with(".zst") || lower.ends_with(".zstd") => "zstd".into(),
        None => "none".into(),
    };
    let seq = Sequential { source, at: 0, len };
    match compression.as_str() {
        "none" | "" => Ok(Box::new(BufReader::with_capacity(CHUNK, seq))),
        "gzip" | "gz" => {
            if len > WHOLE_LIMIT {
                return Err(Error::program_limit(format!(
                    "{location}: a compressed file is read whole, and this one is over {WHOLE_LIMIT} bytes"
                )));
            }
            let mut raw = Vec::with_capacity(len as usize);
            BufReader::new(seq)
                .read_to_end(&mut raw)
                .map_err(|e| io(location, e))?;
            let out =
                crate::codec::deflate::gunzip_up_to(&raw, WHOLE_LIMIT as usize).map_err(bad)?;
            Ok(Box::new(std::io::Cursor::new(out)))
        }
        "zstd" | "zst" => {
            let decoder = ruzstd::decoding::StreamingDecoder::new(BufReader::new(seq))
                .map_err(|e| io(location, e))?;
            Ok(Box::new(BufReader::with_capacity(CHUNK, decoder)))
        }
        other => Err(Error::invalid_parameter(format!(
            "compression must be gzip, zstd or none, not {other}"
        ))),
    }
}

// ---------------------------------------------------------------------
// Common to the connectors
// ---------------------------------------------------------------------

fn location(o: &Options) -> Result<&str> {
    o.get("location")
        .or_else(|| o.get("filename"))
        .or_else(|| o.get("url"))
        .ok_or_else(|| {
            Error::invalid_parameter(
                "a file's foreign table needs a location: OPTIONS (location '…')",
            )
        })
}

/// A boolean option (`'true'`/`'false'`, `on`/`off`, `1`/`0`); false
/// when not given.
fn truthy(o: &Options, k: &str) -> Result<bool> {
    match o.get(k).map(str::to_ascii_lowercase).as_deref() {
        None | Some("false" | "off" | "0") => Ok(false),
        Some("true" | "on" | "1") => Ok(true),
        Some(v) => Err(Error::invalid_parameter(format!(
            "{k} is true or false, not \"{v}\""
        ))),
    }
}

/// `%xx` escapes undone (a malformed one kept as written).
fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn locations(o: &Options) -> Vec<Location> {
    match location(o) {
        // A pattern's files are checked one by one when read; its
        // directory now.
        Ok(l) => vec![location_of(l)],
        Err(_) => Vec::new(),
    }
}

/// Rows filtered by the sent conjuncts and cut at the limit.
struct Filtered {
    conjuncts: Vec<Conjunct>,
    limit: Option<u64>,
    made: u64,
}

impl Filtered {
    fn new(req: &Request) -> Filtered {
        Filtered {
            conjuncts: req.conjuncts.clone(),
            limit: req.limit,
            made: 0,
        }
    }

    fn done(&self) -> bool {
        self.limit.is_some_and(|l| self.made >= l)
    }

    /// Whether `row` is kept (counted toward the limit).
    fn keep(&mut self, row: &[Value]) -> bool {
        if self.done() || !self.conjuncts.iter().all(|c| matches(c, row)) {
            return false;
        }
        self.made += 1;
        true
    }
}

/// Every conjunct, filtered here: exact.
fn bid_all(_: &Options, _: &[SourceColumn], _: &Conjunct) -> Support {
    Support::Exact
}

/// A text as a value of `ty`, by nucleus's own input functions.
fn typed(text: &str, ty: DataType, column: &str, line: u64) -> Result<Value> {
    if ty == DataType::Text {
        return Ok(Value::Text(text.to_string()));
    }
    Value::Text(text.to_string())
        .cast(ty)
        .map_err(|e| Error::invalid_text(format!("line {line}, column {column}: {}", e.message)))
}

/// The type a column's sampled texts all have: whole numbers, numbers,
/// booleans, dates, timestamps, else text.
fn infer(samples: &[&str]) -> DataType {
    let candidates = [
        DataType::BigInt,
        DataType::Float,
        DataType::Bool,
        DataType::Date,
        DataType::Timestamp,
    ];
    let present: Vec<&&str> = samples.iter().filter(|s| !s.is_empty()).collect();
    if present.is_empty() {
        return DataType::Text;
    }
    for ty in candidates {
        let fits = present.iter().all(|s| {
            let s = s.trim();
            match ty {
                DataType::BigInt => {
                    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
                    // Leading zeros are kept as written (codes, not numbers).
                    !digits.is_empty()
                        && digits.bytes().all(|b| b.is_ascii_digit())
                        && (digits.len() == 1 || !digits.starts_with('0'))
                        && s.parse::<i64>().is_ok()
                }
                DataType::Float => {
                    let int = s.strip_prefix(['-', '+']).unwrap_or(s);
                    let int = int.split(['.', 'e', 'E']).next().unwrap_or("");
                    s.parse::<f64>().is_ok_and(|f| f.is_finite())
                        && s.bytes().any(|b| b.is_ascii_digit())
                        && (int.len() <= 1 || !int.starts_with('0'))
                }
                DataType::Bool => matches!(s.to_ascii_lowercase().as_str(), "true" | "false"),
                DataType::Date => {
                    s.len() == 10
                        && s.as_bytes()[4] == b'-'
                        && Value::Text(s.to_string()).cast(DataType::Date).is_ok()
                }
                DataType::Timestamp => {
                    s.len() >= 16
                        && s.as_bytes()[4] == b'-'
                        && Value::Text(s.to_string()).cast(DataType::Timestamp).is_ok()
                }
                _ => false,
            }
        });
        if fits {
            return ty;
        }
    }
    DataType::Text
}

// ---------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------

/// CSV's dialect, from the options: `delimiter` (`,`), `quote` (`"`),
/// `escape` (the quote: `""`), `header` (`true`), `null` (an unquoted
/// empty field), `skip` (lines before the header).
#[derive(Clone)]
struct Dialect {
    delimiter: u8,
    quote: u8,
    escape: u8,
    header: bool,
    null: String,
    skip: u64,
}

fn one_byte(o: &Options, name: &str, default: u8) -> Result<u8> {
    match o.get(name) {
        None => Ok(default),
        Some("\\t") | Some("tab") => Ok(b'\t'),
        Some(s) if s.len() == 1 => Ok(s.as_bytes()[0]),
        Some(s) => Err(Error::invalid_parameter(format!(
            "option {name} must be one character, not \"{s}\""
        ))),
    }
}

fn boolean(o: &Options, name: &str, default: bool) -> Result<bool> {
    match o.get(name).map(|s| s.to_ascii_lowercase()) {
        None => Ok(default),
        Some(s) if matches!(s.as_str(), "true" | "t" | "on" | "yes" | "1") => Ok(true),
        Some(s) if matches!(s.as_str(), "false" | "f" | "off" | "no" | "0") => Ok(false),
        Some(s) => Err(Error::invalid_parameter(format!(
            "option {name} must be true or false, not \"{s}\""
        ))),
    }
}

impl Dialect {
    fn of(o: &Options) -> Result<Dialect> {
        let quote = one_byte(o, "quote", b'"')?;
        Ok(Dialect {
            delimiter: one_byte(o, "delimiter", b',')?,
            quote,
            escape: one_byte(o, "escape", quote)?,
            header: boolean(o, "header", true)?,
            null: o.get("null").unwrap_or("").to_string(),
            skip: o.number("skip", 0..=1_000_000)?.unwrap_or(0),
        })
    }
}

/// How much of a CSV file its dialect is guessed from.
const SNIFF_BYTES: usize = 64 * 1024;

/// The delimiters a file without one named is tried with.
const SNIFF_DELIMITERS: [u8; 4] = *b",\t;|";

/// The dialect of the CSV file `file`: `o`'s, its delimiter and header
/// guessed from its first 64 KiB where `o` names none (§M24.5 Y2).  The
/// delimiter: of `,` tab `;` `|`, the one that splits the most of the
/// first records into the same number of fields, more than one (`,`
/// when none does); `.tsv` files tab.  The header: there unless a
/// column's later values are all of a type (a number, a date, …) that
/// its first value is not.
fn dialect(access: &Access, o: &Options, file: &str) -> Result<Dialect> {
    let mut d = Dialect::of(o)?;
    let delimiter = o.get("delimiter").is_none();
    let header = o.get("header").is_none();
    if delimiter && file.to_ascii_lowercase().contains(".tsv") {
        d.delimiter = b'\t';
        if !header {
            return Ok(d);
        }
    } else if !delimiter && !header {
        return Ok(d);
    }
    let mut sample = Vec::with_capacity(SNIFF_BYTES);
    reader(access, file)?
        .take(SNIFF_BYTES as u64)
        .read_to_end(&mut sample)
        .map_err(|e| io(file, e))?;
    // Whole lines only (a sample cut in a line would read it short).
    if sample.len() == SNIFF_BYTES
        && let Some(end) = sample.iter().rposition(|&b| b == b'\n')
    {
        sample.truncate(end + 1);
    }
    let base = d.clone();
    let records = |delimiter: u8| -> Vec<Record> {
        let mut t = base.clone();
        t.delimiter = delimiter;
        let mut r = Records::new(Box::new(std::io::Cursor::new(sample.clone())), t);
        let mut out = Vec::new();
        for _ in 0..base.skip {
            if !matches!(r.next_record(), Ok(Some(_))) {
                return out;
            }
        }
        while out.len() < 50 {
            match r.next_record() {
                Ok(Some(rec)) => out.push(rec),
                _ => break,
            }
        }
        out
    };
    if delimiter && !file.to_ascii_lowercase().contains(".tsv") {
        // (records of the commonest width, that width), the best kept.
        let mut best = (0usize, 1usize, d.delimiter);
        for c in SNIFF_DELIMITERS {
            let recs = records(c);
            let mut widths: Vec<usize> = recs.iter().map(Vec::len).collect();
            widths.sort_unstable();
            let mut mode = (0usize, 1usize);
            let mut i = 0;
            while i < widths.len() {
                let j = widths[i..].iter().take_while(|&&w| w == widths[i]).count();
                if j > mode.0 || (j == mode.0 && widths[i] > mode.1) {
                    mode = (j, widths[i]);
                }
                i += j;
            }
            if mode.1 > 1 && (mode.0, mode.1) > (best.0, best.1) {
                best = (mode.0, mode.1, c);
            }
        }
        d.delimiter = best.2;
    }
    if header {
        let recs = records(d.delimiter);
        d.header = match recs.split_first() {
            None => true,
            Some((_, [])) => true,
            Some((first, rest)) => {
                let mut typed_column = false;
                let mut first_fits = true;
                for (i, (v, quoted)) in first.iter().enumerate() {
                    let texts: Vec<&str> = rest
                        .iter()
                        .filter_map(|r| r.get(i))
                        .filter(|(t, q)| *q || *t != d.null)
                        .map(|(t, _)| t.as_str())
                        .collect();
                    let ty = infer(&texts);
                    if ty == DataType::Text || texts.is_empty() {
                        continue;
                    }
                    typed_column = true;
                    if *quoted || typed(v, ty, "", 0).is_err() || v.is_empty() {
                        first_fits = false;
                    }
                }
                !typed_column || !first_fits
            }
        };
    }
    Ok(d)
}

/// A record's fields: the text, and whether it was quoted (a quoted
/// empty field is an empty text, not NULL).
type Record = Vec<(String, bool)>;

/// A record's fields as bytes, read into buffers kept from record to
/// record: the fields' bytes one after another, and each one's end and
/// whether it was quoted.
#[derive(Default)]
struct Fields {
    bytes: Vec<u8>,
    ends: Vec<(usize, bool)>,
}

impl Fields {
    /// Field `i`'s bytes and whether it was quoted.
    fn get(&self, i: usize) -> Option<(&[u8], bool)> {
        let &(end, quoted) = self.ends.get(i)?;
        let start = if i == 0 { 0 } else { self.ends[i - 1].0 };
        Some((&self.bytes[start..end], quoted))
    }

    /// Whether every field is UTF-8: the bytes, and each field's end on a
    /// character's boundary.
    fn utf8(&self) -> bool {
        std::str::from_utf8(&self.bytes).is_ok()
            && self
                .ends
                .iter()
                .all(|&(e, _)| self.bytes.get(e).is_none_or(|&b| (b as i8) >= -0x40))
    }
}

/// Reads CSV records (RFC 4180: quoted fields hold delimiters, quotes
/// doubled and line breaks).
struct Records {
    input: Box<dyn BufRead + Send>,
    dialect: Dialect,
    /// The line the next record starts on.
    line: u64,
    /// The bytes read so far.
    at: u64,
    buf: Vec<u8>,
}

impl Records {
    fn new(input: Box<dyn BufRead + Send>, dialect: Dialect) -> Records {
        Records {
            input,
            dialect,
            line: 1,
            at: 0,
            buf: Vec::new(),
        }
    }

    fn next_record(&mut self) -> Result<Option<Record>> {
        let mut f = Fields::default();
        if !self.read(&mut f)? {
            return Ok(None);
        }
        (0..f.ends.len())
            .map(|i| {
                let (b, quoted) = f.get(i).expect("a field");
                Ok((utf8(b, self.line)?, quoted))
            })
            .collect::<Result<Record>>()
            .map(Some)
    }

    /// The next record into `f`; `false` at the end.  A field's bytes are
    /// taken a run at a time: up to the next delimiter or line break
    /// outside quotes, up to the next quote (or escape) inside.
    fn read(&mut self, f: &mut Fields) -> Result<bool> {
        let d = &self.dialect;
        f.bytes.clear();
        f.ends.clear();
        let mut start = 0;
        let mut quoted = false;
        let mut in_quotes = false;
        let mut any = false;
        loop {
            self.buf.clear();
            let n = self
                .input
                .read_until(b'\n', &mut self.buf)
                .map_err(|e| io("reading CSV", e))?;
            if n == 0 {
                if in_quotes {
                    return Err(Error::bad_copy_format(format!(
                        "line {}: a quoted field is not closed",
                        self.line
                    )));
                }
                if !any {
                    return Ok(false);
                }
                break;
            }
            any = true;
            self.line += 1;
            self.at += n as u64;
            // (A line break outside quotes ends the record; inside, it is
            // the field's.)
            let bytes = &self.buf[..];
            let mut i = 0;
            while i < bytes.len() {
                if in_quotes {
                    let j = bytes[i..]
                        .iter()
                        .position(|&b| b == d.quote || b == d.escape)
                        .map_or(bytes.len(), |p| i + p);
                    f.bytes.extend_from_slice(&bytes[i..j]);
                    i = j;
                    if i == bytes.len() {
                        break;
                    }
                    let b = bytes[i];
                    if b == d.escape && d.escape != d.quote && bytes.get(i + 1) == Some(&d.quote) {
                        f.bytes.push(d.quote);
                        i += 2;
                        continue;
                    }
                    if b == d.quote {
                        if d.escape == d.quote && bytes.get(i + 1) == Some(&d.quote) {
                            f.bytes.push(d.quote);
                            i += 2;
                            continue;
                        }
                        in_quotes = false;
                        i += 1;
                        continue;
                    }
                    // An escape before anything but a quote: itself.
                    f.bytes.push(b);
                    i += 1;
                    continue;
                }
                if bytes[i] == d.quote && f.bytes.len() == start && !quoted {
                    in_quotes = true;
                    quoted = true;
                    i += 1;
                    continue;
                }
                let j = bytes[i..]
                    .iter()
                    .position(|&b| b == d.delimiter || b == b'\n' || b == b'\r')
                    .map_or(bytes.len(), |p| i + p);
                f.bytes.extend_from_slice(&bytes[i..j]);
                i = j;
                if i == bytes.len() {
                    break;
                }
                if bytes[i] == d.delimiter {
                    f.ends.push((f.bytes.len(), quoted));
                    start = f.bytes.len();
                    quoted = false;
                    i += 1;
                } else {
                    break;
                }
            }
            if !in_quotes {
                break;
            }
        }
        f.ends.push((f.bytes.len(), quoted));
        Ok(true)
    }
}

fn utf8(b: &[u8], line: u64) -> Result<String> {
    String::from_utf8(b.to_vec())
        .map_err(|_| Error::untranslatable(format!("line {line}: the file is not UTF-8")))
}

/// A CSV file's header (or `column1`, …) and its records' first
/// `SAMPLE_ROWS`, typed.
fn csv_columns(access: &Access, location: &str, d: &Dialect) -> Result<Vec<SourceColumn>> {
    let mut records = Records::new(reader(access, location)?, d.clone());
    for _ in 0..d.skip {
        if records.next_record()?.is_none() {
            break;
        }
    }
    let header = if d.header {
        records.next_record()?
    } else {
        None
    };
    let mut sample: Vec<Record> = Vec::new();
    while sample.len() < SAMPLE_ROWS {
        match records.next_record()? {
            Some(r) => sample.push(r),
            None => break,
        }
    }
    let width = header
        .as_ref()
        .map(|h| h.len())
        .or_else(|| sample.iter().map(|r| r.len()).max())
        .unwrap_or(0);
    let mut cols = Vec::with_capacity(width);
    for i in 0..width {
        let mut name = header
            .as_ref()
            .and_then(|h| h.get(i))
            .map(|(n, _)| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("column{}", i + 1));
        if cols.iter().any(|c: &SourceColumn| c.name == name) {
            name = format!("{name}_{}", i + 1);
        }
        let texts: Vec<&str> = sample
            .iter()
            .filter_map(|r| r.get(i))
            .filter(|(t, q)| *q || *t != d.null)
            .map(|(t, _)| t.as_str())
            .collect();
        cols.push(SourceColumn {
            name,
            ty: infer(&texts),
            nullable: true,
        });
    }
    Ok(cols)
}

/// The file's field of each of `cols`: by name from its header (read
/// from `r`), else by position.
fn header_map(r: &mut Records, d: &Dialect, cols: &[SourceColumn]) -> Result<Vec<Option<usize>>> {
    if !d.header {
        return Ok((0..cols.len()).map(Some).collect());
    }
    let h = r.next_record()?.unwrap_or_default();
    let names: Vec<String> = h.into_iter().map(|(n, _)| n.trim().to_string()).collect();
    Ok(cols
        .iter()
        .enumerate()
        .map(|(i, c)| {
            names
                .iter()
                .position(|n| n == &c.name)
                .or_else(|| names.iter().position(|n| n.eq_ignore_ascii_case(&c.name)))
                .or_else(|| (names.get(i).is_some_and(|n| n.is_empty())).then_some(i))
        })
        .collect())
}

/// Rows a batch of a CSV file's columns holds.
const CSV_BATCH: usize = 8 * 1024;
/// The bytes a part of a CSV file split for several threads reads.
const CSV_SPLIT: u64 = 4 << 20;

/// What a CSV file's part reads.
enum CsvRange {
    /// The whole file (decompressed, from any source), its skipped lines
    /// and header read when it is opened.
    File,
    /// The records starting from `at` of a local, uncompressed file
    /// without a quote (or an escape): its records are its lines, so a
    /// part starts after the first line break before `at`.
    Bytes { at: u64 },
}

/// A part of a CSV read as columns: its records parsed into the columns'
/// vectors a batch at a time, each field's text converted as a row's is
/// (by nucleus's own input functions), the rows the conjuncts let
/// through.
struct CsvPart {
    access: Access,
    file: Arc<str>,
    dialect: Dialect,
    range: CsvRange,
    /// Its records start before this byte of the file (a part of a file
    /// split).
    end: Option<u64>,
    cols: Arc<[SourceColumn]>,
    wanted: Arc<[bool]>,
    conjuncts: Arc<[Conjunct]>,
    /// The table's columns' fields (a range's given; a whole file's read
    /// from its header).
    map: Option<Arc<[Option<usize>]>>,
    records: Option<Records>,
    /// For a range: where its records start, and the line of that start
    /// (counted only for an error's message).
    from: u64,
    first_line: Option<u64>,
    fields: Fields,
    done: bool,
}

impl CsvPart {
    /// The records, opened.
    fn open(&mut self) -> Result<()> {
        let d = &self.dialect;
        match self.range {
            CsvRange::File => {
                let mut r = Records::new(reader(&self.access, &self.file)?, d.clone());
                for _ in 0..d.skip {
                    r.next_record()?;
                }
                if self.map.is_none() {
                    self.map = Some(header_map(&mut r, d, &self.cols)?.into());
                } else if d.header {
                    r.next_record()?;
                }
                self.records = Some(r);
            }
            CsvRange::Bytes { at } => {
                let source = self.access.open(&self.file)?;
                let len = source.len().map_err(|e| io(&self.file, e))?;
                let back = at.saturating_sub(1);
                let mut input = BufReader::with_capacity(
                    CHUNK,
                    Sequential {
                        source,
                        at: back,
                        len,
                    },
                );
                let mut skipped = Vec::new();
                if at > 0 {
                    input
                        .read_until(b'\n', &mut skipped)
                        .map_err(|e| io(&self.file, e))?;
                }
                let mut r = Records::new(Box::new(input), d.clone());
                r.at = back + skipped.len() as u64;
                self.from = r.at;
                self.records = Some(r);
            }
        }
        Ok(())
    }

    /// The file's line a part's line stands for.
    fn line(&mut self, line: u64) -> u64 {
        match self.range {
            CsvRange::File => line,
            CsvRange::Bytes { .. } => {
                let first = match self.first_line {
                    Some(l) => l,
                    None => {
                        let l = lines_before(&self.access, &self.file, self.from).unwrap_or(0) + 1;
                        self.first_line = Some(l);
                        l
                    }
                };
                first + line - 1
            }
        }
    }

    fn batch(&mut self) -> Result<Option<Columns>> {
        if self.records.is_none() {
            self.open()?;
        }
        let end = self.end;
        let map = self.map.clone().expect("a header read");
        let mut builders: Vec<Option<VectorBuilder>> = self
            .cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                (self.wanted[i] && map[i].is_some()).then(|| VectorBuilder::new(c.ty, CSV_BATCH))
            })
            .collect();
        let mut n = 0;
        while n < CSV_BATCH {
            let r = self.records.as_mut().expect("opened");
            if end.is_some_and(|e| r.at >= e) {
                self.done = true;
                break;
            }
            let line = r.line;
            if !r.read(&mut self.fields)? {
                self.done = true;
                break;
            }
            if !self.fields.utf8() {
                let line = self.line(line + 1);
                return Err(Error::untranslatable(format!(
                    "{}: line {line}: the file is not UTF-8",
                    self.file
                )));
            }
            for (i, b) in builders.iter_mut().enumerate() {
                let Some(b) = b else { continue };
                let Some((bytes, quoted)) = map[i].and_then(|j| self.fields.get(j)) else {
                    b.push_null();
                    continue;
                };
                // (UTF-8: checked above.)
                let text = std::str::from_utf8(bytes).unwrap_or_default();
                if !quoted && text == self.dialect.null {
                    b.push_null();
                } else if let Err(e) = b.push_text(text) {
                    let line = self.line(line);
                    return Err(Error::invalid_text(format!(
                        "{}: line {line}, column {}: {}",
                        self.file, self.cols[i].name, e.message
                    )));
                }
            }
            n += 1;
        }
        if n == 0 {
            return Ok(None);
        }
        let vectors: Vec<Vector> = builders
            .into_iter()
            .map(|b| b.map_or(Vector::Const(Value::Null), VectorBuilder::finish))
            .collect();
        let sel = select(&self.conjuncts, &vectors, Sel::All(n));
        Ok(Some(Columns {
            len: n,
            vectors,
            sel,
        }))
    }
}

impl Iterator for CsvPart {
    type Item = Result<Columns>;

    fn next(&mut self) -> Option<Result<Columns>> {
        if self.done {
            return None;
        }
        match self.batch() {
            Ok(c) => c.map(Ok),
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// The line breaks before byte `at` of a file.
fn lines_before(access: &Access, file: &str, at: u64) -> Result<u64> {
    let source = access.open(file)?;
    let mut n = 0;
    let mut pos = 0;
    while pos < at {
        let want = (at - pos).min(CHUNK as u64) as usize;
        let b = source.read_at(pos, want).map_err(|e| io(file, e))?;
        if b.is_empty() {
            break;
        }
        n += b.iter().filter(|&&x| x == b'\n').count() as u64;
        pos += b.len() as u64;
    }
    Ok(n)
}

/// Where a local, uncompressed CSV file of `len` bytes may be split, its
/// header ending at `body`: every [`CSV_SPLIT`] bytes past it — when the
/// file holds no quote or escape character, so that every line break
/// ends a record (one read of the file finds out).  Empty: not split.
fn csv_splits(
    source: &dyn ByteSource,
    file: &str,
    len: u64,
    body: u64,
    d: &Dialect,
) -> Result<Vec<u64>> {
    if len.saturating_sub(body) < 2 * CSV_SPLIT {
        return Ok(Vec::new());
    }
    let mut pos = body;
    while pos < len {
        let want = (len - pos).min(CSV_SPLIT) as usize;
        let b = source.read_at(pos, want).map_err(|e| io(file, e))?;
        if b.is_empty() {
            break;
        }
        if b.contains(&d.quote) || b.contains(&d.escape) {
            return Ok(Vec::new());
        }
        pos += b.len() as u64;
    }
    Ok((1..)
        .map(|k| body + k * CSV_SPLIT)
        .take_while(|&at| at < len)
        .collect())
}

/// `csv`: comma-separated values (RFC 4180).
pub struct Csv;

impl Connector for Csv {
    fn name(&self) -> &str {
        "csv"
    }

    fn extensions(&self) -> &[&str] {
        &["csv", "tsv"]
    }

    fn check(&self, o: &Options) -> Result<()> {
        Dialect::of(o).map(|_| ())
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        locations(o)
    }

    fn bid(&self, o: &Options, c: &[SourceColumn], j: &Conjunct) -> Support {
        bid_all(o, c, j)
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let access = Access::new(cx, o);
        let first = access.expand(location(o)?)?.remove(0);
        let d = dialect(&access, o, &first)?;
        csv_columns(&access, &first, &d)
    }

    fn batches(&self, _: &Options) -> bool {
        true
    }

    /// A part a file — a large local uncompressed file without quotes a
    /// part every [`CSV_SPLIT`] bytes, for several threads.
    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let access = Access::new(cx, o);
        let l = location(o)?.to_string();
        let wanted: Arc<[bool]> = (0..cols.len())
            .map(|i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let conjuncts: Arc<[Conjunct]> = req.conjuncts.clone().into();
        let cols: Arc<[SourceColumn]> = cols.into();
        let local = |f: &str| {
            !f.starts_with("s3://")
                && !f.starts_with("https://")
                && !f.starts_with("http://")
                && access
                    .option("compression")
                    .is_none_or(|c| c.is_empty() || c.eq_ignore_ascii_case("none"))
                && {
                    let lower = f.to_ascii_lowercase();
                    !lower.ends_with(".gz") && !lower.ends_with(".zst") && !lower.ends_with(".zstd")
                }
        };
        let mut parts: Vec<Part> = Vec::new();
        for file in access.expand(&l)? {
            let d = dialect(&access, o, &file)?;
            let part = |range, end, map: Option<Arc<[Option<usize>]>>| CsvPart {
                access: access.clone(),
                file: file.as_str().into(),
                dialect: d.clone(),
                range,
                end,
                cols: cols.clone(),
                wanted: wanted.clone(),
                conjuncts: conjuncts.clone(),
                map,
                records: None,
                from: 0,
                first_line: None,
                fields: Fields::default(),
                done: false,
            };
            let mut splits = Vec::new();
            let mut map = None;
            if local(&file) {
                let source = access.open(&file)?;
                let len = source.len().map_err(|e| io(&file, e))?;
                if len >= 2 * CSV_SPLIT {
                    // The header (and the lines skipped): where the body
                    // starts, and the columns' fields.
                    let mut r = Records::new(reader(&access, &file)?, d.clone());
                    for _ in 0..d.skip {
                        r.next_record()?;
                    }
                    let m = header_map(&mut r, &d, &cols)?;
                    splits = csv_splits(&*source, &file, len, r.at, &d)?;
                    map = Some(Arc::<[Option<usize>]>::from(m));
                }
            }
            let Some(&first) = splits.first() else {
                parts.push(Box::new(part(CsvRange::File, None, None)));
                continue;
            };
            // The first part from the file's start (its header read
            // again), the others from a split each.
            parts.push(Box::new(part(CsvRange::File, Some(first), map.clone())));
            for (k, &at) in splits.iter().enumerate() {
                let end = splits.get(k + 1).copied();
                parts.push(Box::new(part(CsvRange::Bytes { at }, end, map.clone())));
            }
        }
        Ok(Some(parts))
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let access = Access::new(cx, o);
        let l = location(o)?.to_string();
        let files = access.expand(&l)?;
        let null = Dialect::of(o)?.null;
        let o = o.clone();
        let cols = cols.to_vec();
        let wanted: Vec<bool> = (0..cols.len())
            .map(|i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let mut filter = Filtered::new(req);
        let mut files = files.into_iter();
        let mut current: Option<(Records, Vec<Option<usize>>, String)> = None;
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if filter.done() {
                    return None;
                }
                if current.is_none() {
                    let file = files.next()?;
                    let opened = (|| -> Result<_> {
                        let d = dialect(&access, &o, &file)?;
                        let mut r = Records::new(reader(&access, &file)?, d.clone());
                        for _ in 0..d.skip {
                            r.next_record()?;
                        }
                        let map = header_map(&mut r, &d, &cols)?;
                        Ok((r, map, file.clone()))
                    })();
                    match opened {
                        Ok(c) => current = Some(c),
                        Err(e) => return Some(Err(e)),
                    }
                }
                let (records, map, file) = current.as_mut().expect("opened");
                let line = records.line;
                let rec = match records.next_record() {
                    Ok(Some(r)) => r,
                    Ok(None) => {
                        current = None;
                        continue;
                    }
                    Err(e) => {
                        return Some(Err(Error::invalid_text(format!("{file}: {}", e.message))));
                    }
                };
                let mut row: Row = Vec::with_capacity(cols.len());
                for (i, c) in cols.iter().enumerate() {
                    if !wanted[i] {
                        row.push(Value::Null);
                        continue;
                    }
                    let v = match map[i].and_then(|j| rec.get(j)) {
                        None => Value::Null,
                        Some((t, false)) if *t == null => Value::Null,
                        Some((t, _)) => match typed(t, c.ty, &c.name, line) {
                            Ok(v) => v,
                            Err(e) => {
                                return Some(Err(Error::invalid_text(format!(
                                    "{file}: {}",
                                    e.message
                                ))));
                            }
                        },
                    };
                    row.push(v);
                }
                if filter.keep(&row) {
                    return Some(Ok(row));
                }
            }
        })))
    }
}

// ---------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------

/// A JSON value (RFC 8259).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    /// A number as written (its type decided by its column).
    Number(String),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub(crate) fn parse(s: &str) -> std::result::Result<Json, String> {
        let mut p = JsonParser {
            b: s.as_bytes(),
            i: 0,
            depth: 0,
        };
        let v = p.value()?;
        p.ws();
        if p.i != p.b.len() {
            return Err(format!("unexpected text at byte {}", p.i));
        }
        Ok(v)
    }

    /// Its JSON text.
    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::Str(s) => nucleus_sql::ext::json_string(s, out),
            Json::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Object(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    nucleus_sql::ext::json_string(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    fn text(&self) -> String {
        let mut s = String::new();
        self.write(&mut s);
        s
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            Json::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn value(&mut self) -> std::result::Result<Json, String> {
        self.ws();
        let Some(&c) = self.b.get(self.i) else {
            return Err("unexpected end".into());
        };
        match c {
            b'{' | b'[' => {
                self.depth += 1;
                if self.depth > 512 {
                    return Err("nested too deeply".into());
                }
                self.i += 1;
                let v = if c == b'{' {
                    self.object()?
                } else {
                    self.array()?
                };
                self.depth -= 1;
                Ok(v)
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' if self.b[self.i..].starts_with(b"true") => {
                self.i += 4;
                Ok(Json::Bool(true))
            }
            b'f' if self.b[self.i..].starts_with(b"false") => {
                self.i += 5;
                Ok(Json::Bool(false))
            }
            b'n' if self.b[self.i..].starts_with(b"null") => {
                self.i += 4;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => {
                let start = self.i;
                self.i += 1;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.i += 1;
                }
                let n = std::str::from_utf8(&self.b[start..self.i]).expect("ASCII");
                if n.parse::<f64>().is_err() {
                    return Err(format!("bad number {n}"));
                }
                Ok(Json::Number(n.to_string()))
            }
            _ => Err(format!("unexpected character at byte {}", self.i)),
        }
    }

    fn object(&mut self) -> std::result::Result<Json, String> {
        let mut out = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Json::Object(out));
        }
        loop {
            self.ws();
            if self.b.get(self.i) != Some(&b'"') {
                return Err(format!("expected a key at byte {}", self.i));
            }
            let k = self.string()?;
            self.ws();
            if self.b.get(self.i) != Some(&b':') {
                return Err(format!("expected : at byte {}", self.i));
            }
            self.i += 1;
            let v = self.value()?;
            out.push((k, v));
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Json::Object(out));
                }
                _ => return Err(format!("expected , or }} at byte {}", self.i)),
            }
        }
    }

    fn array(&mut self) -> std::result::Result<Json, String> {
        let mut out = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Json::Array(out));
        }
        loop {
            out.push(self.value()?);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Json::Array(out));
                }
                _ => return Err(format!("expected , or ] at byte {}", self.i)),
            }
        }
    }

    fn string(&mut self) -> std::result::Result<String, String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\' {
                if self.b[self.i] < 0x20 {
                    return Err("a control character in a string".into());
                }
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "not UTF-8")?);
            match self.b.get(self.i) {
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    let e = *self.b.get(self.i + 1).ok_or("unexpected end")?;
                    self.i += 2;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp)
                                && self.b.get(self.i) == Some(&b'\\')
                                && self.b.get(self.i + 1) == Some(&b'u')
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                }
                            }
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        _ => return Err("a bad escape".into()),
                    }
                }
                _ => return Err("an unterminated string".into()),
            }
        }
    }

    fn hex4(&mut self) -> std::result::Result<u32, String> {
        let h = self.b.get(self.i..self.i + 4).ok_or("unexpected end")?;
        self.i += 4;
        u32::from_str_radix(std::str::from_utf8(h).map_err(|_| "bad escape")?, 16)
            .map_err(|_| "bad escape".into())
    }
}

/// The type of a key's sampled values: whole numbers, numbers, booleans,
/// texts; anything mixed or nested is its JSON text.
fn json_type(values: &[&Json]) -> DataType {
    let present: Vec<&&Json> = values.iter().filter(|v| !matches!(v, Json::Null)).collect();
    if present.is_empty() {
        return DataType::Text;
    }
    if present.iter().all(|v| matches!(v, Json::Bool(_))) {
        return DataType::Bool;
    }
    if present
        .iter()
        .all(|v| matches!(v, Json::Number(n) if n.parse::<i64>().is_ok()))
    {
        return DataType::BigInt;
    }
    if present.iter().all(|v| matches!(v, Json::Number(_))) {
        return DataType::Float;
    }
    DataType::Text
}

/// Objects' keys, in the order first seen, typed by their values.
fn json_columns(objects: &[Json]) -> Vec<SourceColumn> {
    let mut names: Vec<String> = Vec::new();
    for o in objects {
        if let Json::Object(fields) = o {
            for (k, _) in fields {
                if !names.contains(k) {
                    names.push(k.clone());
                }
            }
        }
    }
    if names.is_empty() && !objects.is_empty() {
        // Not objects: one column of the values.
        let vals: Vec<&Json> = objects.iter().collect();
        return vec![SourceColumn {
            name: "value".into(),
            ty: json_type(&vals),
            nullable: true,
        }];
    }
    names
        .into_iter()
        .map(|n| {
            let vals: Vec<&Json> = objects.iter().filter_map(|o| o.get(&n)).collect();
            SourceColumn {
                ty: json_type(&vals),
                name: n,
                nullable: true,
            }
        })
        .collect()
}

/// A JSON value as `ty`.
fn json_value(v: Option<&Json>, ty: DataType) -> Result<Value> {
    let Some(v) = v else {
        return Ok(Value::Null);
    };
    Ok(match (v, ty) {
        (Json::Null, _) => Value::Null,
        (Json::Bool(b), DataType::Bool) => Value::Bool(*b),
        (Json::Str(s), DataType::Text) => Value::Text(s.clone()),
        (Json::Str(s), ty) => Value::Text(s.clone()).cast(ty)?,
        (Json::Number(n), DataType::Text) => Value::Text(n.clone()),
        (Json::Number(n), ty) => Value::Text(n.clone()).cast(ty)?,
        (Json::Bool(b), DataType::Text) => Value::Text(b.to_string()),
        (v, DataType::Text) => Value::Text(v.text()),
        (v, ty) => Value::Text(v.text()).cast(ty)?,
    })
}

/// A row of `cols` from a JSON object (or the value itself, for the one
/// `value` column of a file of non-objects).
fn json_row(o: &Json, cols: &[SourceColumn], wanted: &[bool]) -> Result<Row> {
    let mut row = Vec::with_capacity(cols.len());
    let whole = !matches!(o, Json::Object(_)) && cols.len() == 1 && cols[0].name == "value";
    for (i, c) in cols.iter().enumerate() {
        if !wanted[i] {
            row.push(Value::Null);
            continue;
        }
        let v = if whole { Some(o) } else { o.get(&c.name) };
        row.push(
            json_value(v, c.ty)
                .map_err(|e| Error::invalid_text(format!("key {}: {}", c.name, e.message)))?,
        );
    }
    Ok(row)
}

/// The array of rows inside a JSON document: at `path` (`data.items`,
/// keys and indexes by dots), else the document if it is an array, else
/// the document as one row.
fn rows_at(doc: Json, path: Option<&str>) -> Result<Vec<Json>> {
    let mut at = doc;
    if let Some(p) = path {
        for key in p
            .trim_start_matches("$.")
            .split('.')
            .filter(|k| !k.is_empty())
        {
            at = at.get(key).cloned().ok_or_else(|| {
                Error::invalid_parameter(format!("the document has nothing at {p}"))
            })?;
        }
    }
    Ok(match at {
        Json::Array(a) => a,
        other => vec![other],
    })
}

/// The values one JSON document (`json`) or one line each (`ndjson`).
fn json_input(
    access: &Access,
    file: &str,
    lines: bool,
) -> Result<Box<dyn Iterator<Item = Result<Json>> + Send>> {
    let mut input = reader(access, file)?;
    if lines {
        let file = file.to_string();
        let mut line = 0u64;
        let mut buf = String::new();
        return Ok(Box::new(std::iter::from_fn(move || {
            loop {
                buf.clear();
                match input.read_line(&mut buf) {
                    Ok(0) => return None,
                    Ok(_) => {}
                    Err(e) => return Some(Err(io(&file, e))),
                }
                line += 1;
                let t = buf.trim();
                if t.is_empty() {
                    continue;
                }
                return Some(
                    Json::parse(t)
                        .map_err(|e| Error::invalid_text(format!("{file}, line {line}: {e}"))),
                );
            }
        })));
    }
    let mut text = String::new();
    input
        .take(WHOLE_LIMIT)
        .read_to_string(&mut text)
        .map_err(|e| io(file, e))?;
    let doc = Json::parse(&text).map_err(|e| Error::invalid_text(format!("{file}: {e}")))?;
    let rows = rows_at(doc, access.option("path"))?;
    Ok(Box::new(rows.into_iter().map(Ok)))
}

/// `ndjson` (one JSON value a line) and `json` (a document: its array of
/// rows, at `path`): an HTTP API's answer among them (PLAN.md §M24 X10).
pub struct JsonFiles {
    lines: bool,
}

impl JsonFiles {
    /// `ndjson`.
    pub fn lines() -> JsonFiles {
        JsonFiles { lines: true }
    }

    /// `json`.
    pub fn document() -> JsonFiles {
        JsonFiles { lines: false }
    }
}

impl Connector for JsonFiles {
    fn name(&self) -> &str {
        if self.lines { "ndjson" } else { "json" }
    }

    fn extensions(&self) -> &[&str] {
        if self.lines {
            &["ndjson", "jsonl"]
        } else {
            &["json"]
        }
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        locations(o)
    }

    fn bid(&self, o: &Options, c: &[SourceColumn], j: &Conjunct) -> Support {
        bid_all(o, c, j)
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let access = Access::new(cx, o);
        let first = access.expand(location(o)?)?.remove(0);
        let sample: Vec<Json> = json_input(&access, &first, self.lines)?
            .take(SAMPLE_ROWS)
            .collect::<Result<_>>()?;
        let cols = json_columns(&sample);
        if cols.is_empty() {
            return Err(Error::invalid_parameter(format!(
                "{first} has no rows to take columns from"
            )));
        }
        Ok(cols)
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let access = Access::new(cx, o);
        let files = access.expand(location(o)?)?;
        let cols = cols.to_vec();
        let wanted: Vec<bool> = (0..cols.len())
            .map(|i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let lines = self.lines;
        let mut filter = Filtered::new(req);
        let mut files = files.into_iter();
        let mut current: Option<Box<dyn Iterator<Item = Result<Json>> + Send>> = None;
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if filter.done() {
                    return None;
                }
                if current.is_none() {
                    let f = files.next()?;
                    match json_input(&access, &f, lines) {
                        Ok(i) => current = Some(i),
                        Err(e) => return Some(Err(e)),
                    }
                }
                let v = match current.as_mut().expect("opened").next() {
                    None => {
                        current = None;
                        continue;
                    }
                    Some(Err(e)) => return Some(Err(e)),
                    Some(Ok(v)) => v,
                };
                let row = match json_row(&v, &cols, &wanted) {
                    Ok(r) => r,
                    Err(e) => return Some(Err(e)),
                };
                if filter.keep(&row) {
                    return Some(Ok(row));
                }
            }
        })))
    }
}

// ---------------------------------------------------------------------
// Parquet
// ---------------------------------------------------------------------

/// `parquet`: Apache Parquet files, by this module's own reader.
pub struct Parquet;

impl Connector for Parquet {
    fn name(&self) -> &str {
        "parquet"
    }

    fn extensions(&self) -> &[&str] {
        &["parquet", "parq"]
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        locations(o)
    }

    fn bid(&self, o: &Options, c: &[SourceColumn], j: &Conjunct) -> Support {
        bid_all(o, c, j)
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let access = Access::new(cx, o);
        let first = access.expand(location(o)?)?.remove(0);
        let f = crate::parquet::ParquetFile::open_at(access.open(&first)?, &first).map_err(bad)?;
        Ok(f.columns()
            .iter()
            .map(|c| SourceColumn {
                name: c.name.clone(),
                ty: c.data_type,
                nullable: c.nullable,
            })
            .collect())
    }

    fn batches(&self, _: &Options) -> bool {
        true
    }

    /// A part a row group (of each file of a pattern, their footers read
    /// now), each read, skipped by its statistics or decoded, by the
    /// thread that takes it.
    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let access = Access::new(cx, o);
        let files = access.expand(location(o)?)?;
        let wanted: Arc<[usize]> = (0..cols.len())
            .filter(|&i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let conjuncts: Arc<[Conjunct]> = req.conjuncts.clone().into();
        let cols: Arc<[SourceColumn]> = cols.into();
        let mut parts: Vec<Part> = Vec::new();
        for name in files {
            let file = Arc::new(
                crate::parquet::ParquetFile::open_at(access.open(&name)?, &name).map_err(bad)?,
            );
            let map: Arc<[Option<usize>]> = cols
                .iter()
                .map(|c| file.columns().iter().position(|p| p.name == c.name))
                .collect();
            let name: Arc<str> = name.into();
            for rg in 0..file.row_groups().len() {
                let part = RowGroupPart {
                    file: file.clone(),
                    name: name.clone(),
                    rg,
                    cols: cols.clone(),
                    map: map.clone(),
                    wanted: wanted.clone(),
                    conjuncts: conjuncts.clone(),
                };
                parts.push(Box::new(std::iter::once_with(move || part.read())));
            }
        }
        Ok(Some(parts))
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let access = Access::new(cx, o);
        let files = access.expand(location(o)?)?;
        let cols = cols.to_vec();
        let wanted: Vec<usize> = (0..cols.len())
            .filter(|&i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let conjuncts = req.conjuncts.clone();
        let mut filter = Filtered::new(req);
        let mut files = files.into_iter();
        // The open file, its columns for ours, the next row group.
        let mut file: Option<(
            crate::parquet::ParquetFile,
            Vec<Option<usize>>,
            usize,
            String,
        )> = None;
        let mut batch: std::vec::IntoIter<Row> = Vec::new().into_iter();
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if filter.done() {
                    return None;
                }
                if let Some(row) = batch.next() {
                    if filter.keep(&row) {
                        return Some(Ok(row));
                    }
                    continue;
                }
                if file.is_none() {
                    let name = files.next()?;
                    let opened = (|| -> Result<_> {
                        let f = crate::parquet::ParquetFile::open_at(access.open(&name)?, &name)
                            .map_err(bad)?;
                        let map = cols
                            .iter()
                            .map(|c| f.columns().iter().position(|p| p.name == c.name))
                            .collect();
                        Ok((f, map, 0usize, name.clone()))
                    })();
                    match opened {
                        Ok(f) => file = Some(f),
                        Err(e) => return Some(Err(e)),
                    }
                }
                let (f, map, next, name) = file.as_mut().expect("opened");
                if *next >= f.row_groups().len() {
                    file = None;
                    continue;
                }
                let rg = *next;
                *next += 1;
                match skip(f, rg, map, &conjuncts) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => return Some(Err(e)),
                }
                let theirs: Vec<usize> = wanted.iter().filter_map(|&i| map[i]).collect();
                let read = match f.read(rg, &theirs) {
                    Ok(r) => r,
                    Err(e) => return Some(Err(Error::io(format!("{name}: {}", bad(e).message)))),
                };
                let n = f.row_groups()[rg].num_rows as usize;
                let mut rows: Vec<Row> = (0..n).map(|_| vec![Value::Null; cols.len()]).collect();
                for (&ours, vals) in wanted.iter().filter(|&&i| map[i].is_some()).zip(read) {
                    for (r, v) in rows.iter_mut().zip(vals) {
                        r[ours] = v;
                    }
                }
                // Values of another type than the column's (a file of a
                // pattern typed otherwise): cast.
                for r in &mut rows {
                    for &i in &wanted {
                        let v = &mut r[i];
                        if !matches!(v, Value::Null) && v.data_type() != Some(cols[i].ty) {
                            match std::mem::replace(v, Value::Null).cast(cols[i].ty) {
                                Ok(c) => *v = c,
                                Err(e) => return Some(Err(e)),
                            }
                        }
                    }
                }
                batch = rows.into_iter();
            }
        })))
    }
}

/// A Parquet row group's columns, as a part of a read as columns: the
/// table's columns read from it (another type's values cast), the rows
/// the conjuncts let through.  Read by the thread that asks for it.
struct RowGroupPart {
    file: Arc<crate::parquet::ParquetFile>,
    name: Arc<str>,
    rg: usize,
    /// The table's columns, and each one's in the file.
    cols: Arc<[SourceColumn]>,
    map: Arc<[Option<usize>]>,
    /// The table's columns read.
    wanted: Arc<[usize]>,
    conjuncts: Arc<[Conjunct]>,
}

impl RowGroupPart {
    fn read(&self) -> Result<Columns> {
        let f = &self.file;
        if skip(f, self.rg, &self.map, &self.conjuncts)? {
            return Ok(Columns {
                len: 0,
                vectors: vec![Vector::Const(Value::Null); self.cols.len()],
                sel: Sel::All(0),
            });
        }
        let n = usize::try_from(f.row_groups()[self.rg].num_rows)
            .map_err(|_| Error::io(format!("{}: too many rows", self.name)))?;
        let read: Vec<usize> = self.wanted.iter().filter_map(|&i| self.map[i]).collect();
        let mut got = f
            .read_columns(self.rg, &read)
            .map_err(|e| Error::io(format!("{}: {}", self.name, bad(e).message)))?
            .into_iter();
        let mut vectors = vec![Vector::Const(Value::Null); self.cols.len()];
        for &i in self.wanted.iter() {
            let Some(j) = self.map[i] else { continue };
            let v = got
                .next()
                .ok_or_else(|| Error::internal("a column not read"))?;
            let ty = self.cols[i].ty;
            // A file of a pattern typed otherwise: its values cast (before
            // the conjuncts test them, as a row's are).
            vectors[i] = if f.columns()[j].data_type == ty {
                v
            } else {
                Vector::typed(
                    (0..n)
                        .map(|r| match v.value(r) {
                            Value::Null => Ok(Value::Null),
                            x => x.cast(ty),
                        })
                        .collect::<Result<Vec<Value>>>()?,
                )
            };
        }
        let sel = select(&self.conjuncts, &vectors, Sel::All(n));
        Ok(Columns {
            len: n,
            vectors,
            sel,
        })
    }
}

/// Whether row group `rg` holds no row the conjuncts let through: by its
/// columns' statistics, and an equality's value by the Bloom filter.
fn skip(
    f: &crate::parquet::ParquetFile,
    rg: usize,
    map: &[Option<usize>],
    conjuncts: &[Conjunct],
) -> Result<bool> {
    let info = &f.row_groups()[rg];
    for c in conjuncts {
        let Some(col) = map[c.column()] else {
            // Not in this file: NULL.
            if !matches!(c, Conjunct::IsNull { negated: false, .. }) {
                return Ok(true);
            }
            continue;
        };
        let Some(st) = info.columns.get(col) else {
            continue;
        };
        // A NaN is above every number: a range's top is not known.
        let nan_unsafe = st.may_contain_nan
            && matches!(
                c,
                Conjunct::Compare {
                    op: Op::Gt | Op::Ge | Op::Ne,
                    ..
                }
            );
        if !nan_unsafe {
            let min = st.min.clone().unwrap_or(Value::Null);
            let max = st.max.clone().unwrap_or(Value::Null);
            if !may_match(c, &min, &max, st.null_count, info.num_rows) {
                return Ok(true);
            }
        }
        if st.has_bloom_filter {
            let values: Vec<&Value> = match c {
                Conjunct::Compare {
                    op: Op::Eq, value, ..
                } => vec![value],
                Conjunct::In { values, .. } => values.iter().collect(),
                _ => Vec::new(),
            };
            if !values.is_empty() {
                let mut any = false;
                for v in values {
                    if f.might_contain(rg, col, v).map_err(bad)? != Some(false) {
                        any = true;
                        break;
                    }
                }
                if !any {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Adds the connectors to a registry.
pub fn register(r: &mut nucleus_sql::ext::Registry) -> Result<()> {
    for c in connectors() {
        r.add_connector(c)?;
    }
    Ok(())
}

/// The connectors, for a registry.
pub fn connectors() -> Vec<Arc<dyn Connector>> {
    vec![
        Arc::new(listed::Listed(Csv)),
        Arc::new(listed::Listed(JsonFiles::lines())),
        Arc::new(listed::Listed(JsonFiles::document())),
        Arc::new(listed::Listed(Parquet)),
        Arc::new(Delta),
        Arc::new(Iceberg),
        Arc::new(HttpJson),
        Arc::new(Mcp),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match() {
        assert!(glob("*.csv", "a.csv"));
        assert!(!glob("*.csv", "a.csvx"));
        assert!(glob("part-?.parquet", "part-1.parquet"));
        assert!(!glob("part-?.parquet", "part-12.parquet"));
        assert!(glob("*", ""));
    }

    #[test]
    fn types_are_inferred() {
        assert_eq!(infer(&["1", "-2", ""]), DataType::BigInt);
        assert_eq!(infer(&["1", "2.5"]), DataType::Float);
        assert_eq!(infer(&["007"]), DataType::Text);
        assert_eq!(infer(&["true", "FALSE"]), DataType::Bool);
        assert_eq!(infer(&["2026-01-02"]), DataType::Date);
        assert_eq!(infer(&["2026-01-02 03:04:05"]), DataType::Timestamp);
        assert_eq!(infer(&["x", "1"]), DataType::Text);
        assert_eq!(infer(&[]), DataType::Text);
    }

    #[test]
    fn csv_records_follow_rfc_4180() {
        let d = Dialect {
            delimiter: b',',
            quote: b'"',
            escape: b'"',
            header: true,
            null: String::new(),
            skip: 0,
        };
        let text = "a,b,c\r\n1,\"x, y\",\"\"\n2,\"line\nbreak\",\"say \"\"hi\"\"\"\n3,,z";
        let mut r = Records::new(Box::new(std::io::Cursor::new(text.as_bytes().to_vec())), d);
        let all: Vec<Record> = std::iter::from_fn(|| r.next_record().unwrap()).collect();
        assert_eq!(all.len(), 4);
        assert_eq!(all[1][1], ("x, y".to_string(), true));
        assert_eq!(all[1][2], (String::new(), true));
        assert_eq!(all[2][1].0, "line\nbreak");
        assert_eq!(all[2][2].0, "say \"hi\"");
        assert_eq!(all[3][1], (String::new(), false));
    }

    #[test]
    fn json_parses_and_types() {
        let v = Json::parse(r#"{"a": 1, "b": [true, null], "c": "é😀", "d": 2.5}"#).unwrap();
        assert_eq!(v.get("a"), Some(&Json::Number("1".into())));
        assert_eq!(v.get("c"), Some(&Json::Str("é😀".into())));
        assert_eq!(v.get("b").unwrap().text(), "[true,null]");
        let rows = vec![
            Json::parse(r#"{"id": 1, "x": 1.5, "tags": [1]}"#).unwrap(),
            Json::parse(r#"{"id": 2, "x": 2, "ok": true}"#).unwrap(),
        ];
        let cols = json_columns(&rows);
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "x", "tags", "ok"]);
        assert_eq!(cols[0].ty, DataType::BigInt);
        assert_eq!(cols[1].ty, DataType::Float);
        assert_eq!(cols[2].ty, DataType::Text);
        assert_eq!(cols[3].ty, DataType::Bool);
        assert!(Json::parse("{\"a\": }").is_err());
        assert!(Json::parse("[1, 2").is_err());
        let doc = Json::parse(r#"{"data": {"items": [{"a": 1}, {"a": 2}]}}"#).unwrap();
        assert_eq!(rows_at(doc, Some("data.items")).unwrap().len(), 2);
    }
}
