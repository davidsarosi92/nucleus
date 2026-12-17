// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Backups in S3-compatible object storage (PLAN.md §M14.18 O3b): a
//! repository of backups at `s3://bucket/prefix`, its files objects under
//! the prefix — AWS S3, MinIO, Cloudflare R2, Backblaze B2, … — over
//! `nucleus-http`, each request signed with AWS Signature Version 4.
//!
//! Configured as the AWS SDKs and CLI are, by environment variables:
//! `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` (for
//! temporary credentials), `AWS_REGION` (or `AWS_DEFAULT_REGION`;
//! `us-east-1` without), and `AWS_ENDPOINT_URL_S3` (or
//! `AWS_ENDPOINT_URL`) for a store other than AWS's — addressed by path
//! (`<endpoint>/<bucket>/<key>`), as MinIO and most others want; AWS's own
//! by its virtual host (`<bucket>.s3.<region>.amazonaws.com`).
//!
//! An object is written whole by one `PUT` and seen only whole: the
//! manifest, written last, makes a backup.  No multipart uploads: a part
//! is about 16 MiB, far below a `PUT`'s 5 GiB.
//!
//! For file sources (PLAN.md §M24): [`S3::get_range`] (a ranged `GET`),
//! [`S3::get_range_if`] (one version only), [`S3::head`] and
//! [`S3::list_objects`] (ListObjectsV2 pages).

use std::io;
use std::time::{Duration, SystemTime};

use nucleus_sql::ext::backups::{Target, register_target};
use nucleus_sql::ext::sha256;

/// Lets `BACKUP TO 's3://…'` and `nucleus restore s3://…` use this module.
pub fn register() {
    register_target("s3", open);
}

/// The repository at `url` (`s3://bucket/prefix`), with the credentials
/// and endpoint of the environment.
pub fn open(url: &str) -> Result<Box<dyn Target>, String> {
    S3::new(url, |k| std::env::var(k).ok()).map(|s| Box::new(s) as Box<dyn Target>)
}

/// A repository in a bucket.
#[derive(Clone)]
pub struct S3 {
    /// `https://host[:port]` (or `http://` to a loopback address).
    endpoint: String,
    /// Keys under `<endpoint>/<bucket>/`, else under the endpoint (the
    /// bucket's virtual host).
    path_style: bool,
    bucket: String,
    /// `""`, or the keys' prefix ending in `/`.
    prefix: String,
    region: String,
    key_id: String,
    secret: String,
    token: Option<String>,
}

impl std::fmt::Debug for S3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// An object: in a listing ([`S3::list_objects`]) or by [`S3::head`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    /// Its key, the repository's prefix left out.
    pub key: String,
    /// Its size in bytes.
    pub size: u64,
    /// Its `ETag`, quotes and all, as `If-Match` takes it
    /// ([`S3::get_range_if`]).
    pub etag: String,
    /// When it was last written, as the store says it: ISO 8601 in a
    /// listing (`2026-12-15T10:00:00.000Z`), an HTTP date from `head`.
    pub last_modified: String,
}

/// A page of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The objects, in key order.
    pub objects: Vec<Object>,
    /// The continuation token of the next page; `None` on the last.
    pub next: Option<String>,
}

/// The most bytes a response may have.
const LIMIT: usize = 64 << 20;

/// The SHA-256 of nothing, hex: an empty body's.
const EMPTY: &str = nucleus_aws::EMPTY_SHA256;

pub use nucleus_aws::{amz_date, hex, uri_encode};

/// A request's `Authorization` by Signature Version 4 for S3: `headers`
/// are the ones signed besides `host` (names in lower case; `x-amz-date`
/// and `x-amz-content-sha256` among them), `uri` the path as sent
/// (encoded), `query` its parameters unencoded ([`nucleus_aws::Signer`]).
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    host: &str,
    uri: &str,
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    payload_hash: &str,
    region: &str,
    key_id: &str,
    secret: &str,
) -> String {
    nucleus_aws::Signer {
        service: "s3",
        region,
        key_id,
        secret,
    }
    .authorization(method, host, uri, query, headers, payload_hash)
}

/// XML's five entities, undone.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The texts of every `<tag>…</tag>` in `xml`.
fn texts<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break };
        out.push(&after[..j]);
        rest = &after[j + close.len()..];
    }
    out
}

impl S3 {
    /// The repository at `url` (`s3://bucket[/prefix]`), its settings read
    /// by `env` (the process's environment, or a test's).
    pub fn new(url: &str, env: impl Fn(&str) -> Option<String>) -> Result<S3, String> {
        let rest = url
            .strip_prefix("s3://")
            .ok_or_else(|| format!("{url}: not an s3:// URL"))?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty()
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        {
            return Err(format!("{url}: not a bucket's name: {bucket:?}"));
        }
        let prefix = prefix.trim_matches('/');
        let prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        let what = url.to_string();
        let creds = nucleus_aws::Credentials::from_env(&env, &what)?;
        let region = nucleus_aws::region(&env);
        let (endpoint, path_style) = match nucleus_aws::endpoint(&env, "S3")? {
            Some(e) => (e, true),
            None => (format!("https://{bucket}.s3.{region}.amazonaws.com"), false),
        };
        Ok(S3 {
            endpoint,
            path_style,
            bucket: bucket.to_string(),
            prefix,
            region,
            key_id: creds.key_id,
            secret: creds.secret,
            token: creds.token,
        })
    }

    /// The path a key is at (encoded), from the endpoint.
    fn path(&self, key: &str) -> String {
        let key = uri_encode(key, true);
        if self.path_style {
            format!("/{}/{key}", uri_encode(&self.bucket, false))
        } else {
            format!("/{key}")
        }
    }

    /// One request, signed; retried a few times when the store or the
    /// network says to try again.
    fn request(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<nucleus_http::Response> {
        self.signed(method, key, query, body, &[], nucleus_http::send, |r| {
            r.status
        })
    }

    /// One request signed — `extra` headers (names in lower case) signed
    /// too but left for `call` to send — made by `call`; retried a few
    /// times on a transient error or HTTP 500/503 (`status`).
    #[allow(clippy::too_many_arguments)]
    fn signed<T>(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        body: Option<&[u8]>,
        extra: &[(&str, &str)],
        call: impl Fn(&nucleus_http::Request<'_>) -> Result<T, nucleus_http::Error>,
        status: impl Fn(&T) -> u16,
    ) -> io::Result<T> {
        let host = nucleus_aws::host_of(&self.endpoint);
        let uri = self.path(key);
        let payload = body.map_or_else(|| EMPTY.to_string(), |b| hex(&sha256(b)));
        let mut url = format!("{}{uri}", self.endpoint);
        if !query.is_empty() {
            url.push('?');
            url.push_str(
                &query
                    .iter()
                    .map(|(k, v)| format!("{}={}", uri_encode(k, false), uri_encode(v, false)))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        let mut wait = Duration::from_millis(250);
        let mut tries = 0;
        loop {
            tries += 1;
            let date = amz_date(SystemTime::now());
            let mut headers: Vec<(&str, &str)> =
                vec![("x-amz-content-sha256", &payload), ("x-amz-date", &date)];
            if let Some(t) = &self.token {
                headers.push(("x-amz-security-token", t));
            }
            let mut to_sign = headers.clone();
            to_sign.extend_from_slice(extra);
            let auth = sign(
                method,
                host,
                &uri,
                query,
                &to_sign,
                &payload,
                &self.region,
                &self.key_id,
                &self.secret,
            );
            headers.push(("Authorization", &auth));
            let r = call(&nucleus_http::Request {
                method,
                url: &url,
                headers: &headers,
                body,
                limit: LIMIT,
                agent: "nucleus-s3",
                ..nucleus_http::Request::default()
            });
            let again = match &r {
                Err(e) => e.transient,
                Ok(r) => matches!(status(r), 500 | 503),
            };
            if !again || tries == 4 {
                return r.map_err(|e| io::Error::other(e.message));
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
    }

    /// The store's options for [`nucleus_http`]: no redirect followed (a
    /// signature is for one host), any address (the endpoint is the
    /// administrator's).
    fn options() -> nucleus_http::Options<'static> {
        nucleus_http::Options {
            redirects: 0,
            public_only: false,
            ..nucleus_http::Options::default()
        }
    }

    /// `len` bytes of the object `key` (under the repository's prefix)
    /// from offset `start` — fewer at its end, none past it; `None` when
    /// there is no such object.  One ranged `GET`, `Range` signed; a store
    /// that ignores `Range` has the slice cut here (within 64 MiB).
    pub fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<Vec<u8>>> {
        self.get_range_if(key, start, len, None)
    }

    /// [`S3::get_range`] of the version whose `ETag` is `etag` (from
    /// [`S3::head`] or [`S3::list_objects`]): an error when the object
    /// has changed (HTTP 412), so a file is never read half from one
    /// version, half from another.
    pub fn get_range_if(
        &self,
        key: &str,
        start: u64,
        len: u64,
        etag: Option<&str>,
    ) -> io::Result<Option<Vec<u8>>> {
        let full = format!("{}{key}", self.prefix);
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let last = start
            .checked_add(len - 1)
            .filter(|&l| l < u64::MAX)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "read s3://{}/{full}: a range past 2^64",
                    self.bucket
                ))
            })?;
        let range = nucleus_http::Range::Span(start, last);
        let spec = range.header().map_err(io::Error::other)?;
        let mut extra = vec![("range", spec.as_str())];
        if let Some(t) = etag {
            extra.push(("if-match", t));
        }
        let o = Self::options();
        let r = self.signed(
            "GET",
            &full,
            &[],
            None,
            &extra,
            |q| nucleus_http::get_range(q, range, etag, &o),
            |r| r.meta.status,
        )?;
        match r.meta.status {
            200 | 206 => Ok(Some(r.body)),
            416 => Ok(Some(Vec::new())),
            404 => Ok(None),
            412 => Err(io::Error::other(format!(
                "read s3://{}/{full}: the object changed (its ETag is no longer {})",
                self.bucket,
                etag.unwrap_or("")
            ))),
            status => Err(self.refused_body("read", &full, status, &r.body)),
        }
    }

    /// The object `key`'s size, `ETag` and `Last-Modified` (an HTTP date
    /// here), by a `HEAD`; `None` when there is no such object.
    pub fn head(&self, key: &str) -> io::Result<Option<Object>> {
        let full = format!("{}{key}", self.prefix);
        let o = Self::options();
        let m = self.signed(
            "HEAD",
            &full,
            &[],
            None,
            &[],
            |q| nucleus_http::head(q, &o),
            |m| m.status,
        )?;
        match m.status {
            200 => Ok(Some(Object {
                key: key.to_string(),
                size: m.content_length().ok_or_else(|| {
                    io::Error::other(format!(
                        "head s3://{}/{full}: no Content-Length",
                        self.bucket
                    ))
                })?,
                etag: m.etag().unwrap_or("").to_string(),
                last_modified: m.last_modified().unwrap_or("").to_string(),
            })),
            404 => Ok(None),
            status => Err(self.refused_body("head", &full, status, &[])),
        }
    }

    /// A page of the objects whose keys start with `prefix` (under the
    /// repository's prefix, which the keys returned leave out), in key
    /// order, by ListObjectsV2 — no delimiter, so every object below:
    /// `continuation` the last page's [`Page::next`], `max_keys` at most
    /// so many (the store's limit, 1000 on AWS, when `None`).
    pub fn list_objects(
        &self,
        prefix: &str,
        continuation: Option<&str>,
        max_keys: Option<u32>,
    ) -> io::Result<Page> {
        let full = format!("{}{prefix}", self.prefix);
        let max = max_keys.map(|m| m.to_string());
        let mut query = vec![("list-type", "2"), ("prefix", full.as_str())];
        if let Some(t) = continuation {
            query.push(("continuation-token", t));
        }
        if let Some(m) = &max {
            query.push(("max-keys", m));
        }
        let body = self.list_xml(&query, &full)?;
        let mut objects = Vec::new();
        for c in texts(&body, "Contents") {
            let first = |tag: &str| texts(c, tag).first().map(|t| unescape(t));
            let Some(k) = first("Key") else { continue };
            let Some(key) = k.strip_prefix(&self.prefix) else {
                continue;
            };
            let size = first("Size")
                .map(|s| s.trim().parse::<u64>())
                .transpose()
                .map_err(|_| {
                    io::Error::other(format!("list s3://{}/{full}: a bad Size", self.bucket))
                })?
                .unwrap_or(0);
            objects.push(Object {
                key: key.to_string(),
                size,
                etag: first("ETag").unwrap_or_default(),
                last_modified: first("LastModified").unwrap_or_default(),
            });
        }
        let truncated = texts(&body, "IsTruncated").first() == Some(&"true");
        let next = if truncated {
            texts(&body, "NextContinuationToken")
                .first()
                .map(|t| unescape(t))
        } else {
            None
        };
        if truncated && next.is_none() {
            return Err(io::Error::other(format!(
                "list s3://{}/{full}: a truncated listing without NextContinuationToken",
                self.bucket
            )));
        }
        Ok(Page { objects, next })
    }

    /// A ListObjectsV2 response's XML.
    fn list_xml(&self, query: &[(&str, &str)], what: &str) -> io::Result<String> {
        let r = self.request("GET", "", query, None)?;
        if r.status != 200 {
            return Err(self.refused("list", what, &r));
        }
        Ok(String::from_utf8_lossy(&r.body).into_owned())
    }

    /// An error for a status and body the store refused with.
    fn refused_body(&self, what: &str, key: &str, status: u16, body: &[u8]) -> io::Error {
        self.refused(
            what,
            key,
            &nucleus_http::Response {
                status,
                headers: Vec::new(),
                body: body[..body.len().min(64 << 10)].to_vec(),
            },
        )
    }

    /// An error for a response the store refused.
    fn refused(&self, what: &str, key: &str, r: &nucleus_http::Response) -> io::Error {
        let body = r.body_text(4096);
        let code = texts(&body, "Code")
            .first()
            .copied()
            .unwrap_or("")
            .to_string();
        let message = texts(&body, "Message")
            .first()
            .copied()
            .unwrap_or("")
            .to_string();
        io::Error::other(format!(
            "{what} s3://{}/{key}: HTTP {} {code} {message}",
            self.bucket, r.status
        ))
    }
}

impl Target for S3 {
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut prefix = format!("{}{}", self.prefix, dir.trim_matches('/'));
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![
                ("list-type", "2"),
                ("delimiter", "/"),
                ("prefix", prefix.as_str()),
            ];
            if let Some(t) = &token {
                query.push(("continuation-token", t));
            }
            let body = self.list_xml(&query, &prefix)?;
            // Objects right under the prefix, and the "directories".
            for c in texts(&body, "Contents") {
                if let Some(k) = texts(c, "Key").first() {
                    let k = unescape(k);
                    if let Some(name) = k.strip_prefix(&prefix).filter(|n| !n.is_empty()) {
                        out.push(name.to_string());
                    }
                }
            }
            for c in texts(&body, "CommonPrefixes") {
                if let Some(p) = texts(c, "Prefix").first() {
                    let p = unescape(p);
                    if let Some(name) = p.strip_prefix(&prefix) {
                        let name = name.trim_end_matches('/');
                        if !name.is_empty() {
                            out.push(name.to_string());
                        }
                    }
                }
            }
            let truncated = texts(&body, "IsTruncated").first() == Some(&"true");
            token = texts(&body, "NextContinuationToken")
                .first()
                .map(|t| unescape(t));
            if !truncated || token.is_none() {
                break;
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn get(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let key = format!("{}{name}", self.prefix);
        let r = self.request("GET", &key, &[], None)?;
        match r.status {
            200 => Ok(Some(r.body)),
            404 => Ok(None),
            _ => Err(self.refused("read", &key, &r)),
        }
    }

    fn put(&self, name: &str, data: &[u8]) -> io::Result<()> {
        let key = format!("{}{name}", self.prefix);
        let r = self.request("PUT", &key, &[], Some(data))?;
        if r.status == 200 {
            Ok(())
        } else {
            Err(self.refused("write", &key, &r))
        }
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        let key = format!("{}{name}", self.prefix);
        let r = self.request("DELETE", &key, &[], None)?;
        if matches!(r.status, 200 | 204 | 404) {
            Ok(())
        } else {
            Err(self.refused("delete", &key, &r))
        }
    }

    fn describe(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_settings() {
        let env = |k: &str| match k {
            "AWS_ACCESS_KEY_ID" => Some("id".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("secret".to_string()),
            _ => None,
        };
        let s = S3::new("s3://bkt/backups/db/", env).unwrap();
        assert_eq!(s.endpoint, "https://bkt.s3.us-east-1.amazonaws.com");
        assert_eq!(
            (s.prefix.as_str(), s.path("x/y")),
            ("backups/db/", "/x/y".into())
        );
        assert_eq!(s.describe(), "s3://bkt/backups/db/");
        assert!(!format!("{s:?}").contains("secret"));
        let local = |k: &str| match k {
            "AWS_ENDPOINT_URL" => Some("http://127.0.0.1:9000/".to_string()),
            "AWS_REGION" => Some("eu-central-1".to_string()),
            _ => env(k),
        };
        let s = S3::new("s3://bkt", local).unwrap();
        assert_eq!(
            (s.endpoint.as_str(), s.prefix.as_str(), s.path("a")),
            ("http://127.0.0.1:9000", "", "/bkt/a".into())
        );
        assert_eq!(s.region, "eu-central-1");
        assert!(S3::new("s3://Bad_Bucket/x", env).is_err());
        assert!(
            S3::new("s3://bkt", |_| None)
                .unwrap_err()
                .contains("AWS_ACCESS_KEY_ID")
        );
        assert!(S3::new("gs://bkt", env).is_err());
    }

    #[test]
    fn listings_read() {
        let xml = "<ListBucketResult><Prefix>r/</Prefix><Contents><Key>r/a&amp;b</Key></Contents>\
                   <CommonPrefixes><Prefix>r/000001-full/</Prefix></CommonPrefixes></ListBucketResult>";
        assert_eq!(texts(xml, "Prefix"), ["r/", "r/000001-full/"]);
        let c: Vec<String> = texts(xml, "Contents")
            .iter()
            .flat_map(|c| texts(c, "Key"))
            .map(unescape)
            .collect();
        assert_eq!(c, ["r/a&b"]);
    }
}
