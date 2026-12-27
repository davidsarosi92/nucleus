// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Just enough HTTP/1.1 for nucleus's modules that call out (PLAN.md
//! §M14.22): a request over TLS (rustls, Mozilla's roots) — plain HTTP
//! only to a loopback or link-local address (a cloud's metadata server)
//! — and its response.  One request a
//! connection.  A private certificate authority (a Vault's, a company's)
//! is trusted beside Mozilla's roots once [`trust_pem`] is given it.
//!
//! For file sources (PLAN.md §M24): [`head`], byte ranges ([`get_range`],
//! RFC 9110 §14), bodies read as they come ([`open`], a [`Stream`]),
//! redirects followed with each target approved by the caller, and an
//! address guard against requests to private networks ([`Options`]).

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A request.
#[derive(Clone, Debug)]
pub struct Request<'a> {
    /// `GET`, `POST`, …
    pub method: &'a str,
    /// `https://host[:port]/path` (or `http://` to a loopback or link-local
    /// address).
    pub url: &'a str,
    /// Headers besides `Host`, `Content-Length`, `Connection` and
    /// `User-Agent`, which are set.
    pub headers: &'a [(&'a str, &'a str)],
    /// The body.
    pub body: Option<&'a [u8]>,
    /// How long connecting, and each read, may take.
    pub timeout: Duration,
    /// How long the whole exchange may take, from connecting to the
    /// response's last byte (`None`: each read's `timeout` alone) — so a
    /// server that sends a byte now and then cannot hold a call.
    pub total: Option<Duration>,
    /// The most bytes a response may have.
    pub limit: usize,
    /// The `User-Agent`.
    pub agent: &'a str,
}

impl Default for Request<'_> {
    fn default() -> Self {
        Request {
            method: "GET",
            url: "",
            headers: &[],
            body: None,
            timeout: Duration::from_secs(30),
            total: Some(Duration::from_secs(300)),
            limit: 16 << 20,
            agent: "nucleus",
        }
    }
}

/// A response: any status (the caller decides what it means).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// The headers, names as sent.
    pub headers: Vec<(String, String)>,
    /// The body (de-chunked).
    pub body: Vec<u8>,
}

impl Response {
    /// The first header called `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `Retry-After`, when it gives seconds.
    pub fn retry_after(&self) -> Option<Duration> {
        self.header("retry-after")?
            .trim()
            .parse::<u64>()
            .ok()
            .map(Duration::from_secs)
    }

    /// The body as text (lossy), at most `max` characters — for messages.
    pub fn body_text(&self, max: usize) -> String {
        let t = String::from_utf8_lossy(&self.body);
        let t = t.trim();
        match t.char_indices().nth(max) {
            Some((i, _)) => format!("{}…", &t[..i]),
            None => t.to_string(),
        }
    }
}

/// Why a request failed (no response).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// What happened (never a header's value).
    pub message: String,
    /// Whether the same request may succeed later (no connection, a
    /// time-out, a cut response) — not a bad URL or a refused address.
    pub transient: bool,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// The certificates [`trust_pem`] added, and the configuration built
/// with them (made again after each addition).
static TRUSTED: Mutex<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    Option<Arc<rustls::ClientConfig>>,
)> = Mutex::new((Vec::new(), None));

/// Trusts the certificate authorities in `pem` (PEM certificates) for
/// every request from now on, beside Mozilla's roots: how many it added.
/// An error when it holds no certificate or one is not a CA's.
pub fn trust_pem(pem: &[u8]) -> Result<usize, String> {
    use rustls::pki_types::pem::PemObject;
    let certs = rustls::pki_types::CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("not PEM certificates: {e}"))?;
    if certs.is_empty() {
        return Err("no certificate in the PEM".into());
    }
    // Each one a usable trust anchor before any is taken.
    let mut check = rustls::RootCertStore::empty();
    for c in &certs {
        check
            .add(c.clone())
            .map_err(|e| format!("a certificate not usable as an authority: {e}"))?;
    }
    let mut t = TRUSTED.lock().unwrap_or_else(|e| e.into_inner());
    let n = certs.len();
    t.0.extend(certs);
    t.1 = None;
    Ok(n)
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut t = TRUSTED.lock().unwrap_or_else(|e| e.into_inner());
    let extra = t.0.clone();
    t.1.get_or_insert_with(|| {
        let mut roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        for c in extra {
            // (Checked by trust_pem.)
            let _ = roots.add(c);
        }
        Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(
                // Post-quantum where the server has it; X25519's key goes along, what
                // the others take without asking again.
                rustls::crypto::CryptoProvider {
                    kx_groups: vec![
                        rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
                        rustls::crypto::aws_lc_rs::kx_group::X25519,
                        rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
                        rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
                    ],
                    ..rustls::crypto::aws_lc_rs::default_provider()
                },
            ))
            .with_safe_default_protocol_versions()
            .expect("AWS-LC supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
        )
    })
    .clone()
}

/// Whether plain HTTP may go to `ip`: a loopback address, or a
/// link-local one (169.254.0.0/16, fe80::/10) — where clouds put their
/// metadata servers (169.254.169.254), answering on the host's own link
/// only.
fn on_this_host(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_link_local(),
        std::net::IpAddr::V6(v) => v.is_loopback() || v.is_unicast_link_local(),
    }
}

/// Sends `r` and reads its response: no redirect followed (a `3xx` is
/// returned), any address the plain-HTTP rule lets through.
pub fn send(r: &Request<'_>) -> Result<Response, Error> {
    send_with(
        r,
        &Options {
            redirects: 0,
            public_only: false,
            ..Options::default()
        },
    )
}

/// Sends `r` under `o` (redirects followed, addresses checked) and reads
/// its whole response, at most `r.limit` bytes of body.
pub fn send_with(r: &Request<'_>, o: &Options<'_>) -> Result<Response, Error> {
    let s = open(r, o)?;
    let (status, headers) = (s.meta.status, s.meta.headers.clone());
    let body = s.bytes()?;
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// A `HEAD` of `r.url` (whatever `r.method` says): the status and
/// headers — [`Meta::content_length`], [`Meta::etag`],
/// [`Meta::last_modified`], [`Meta::accepts_ranges`].
pub fn head(r: &Request<'_>, o: &Options<'_>) -> Result<Meta, Error> {
    let r = Request {
        method: "HEAD",
        body: None,
        ..r.clone()
    };
    Ok(open(&r, o)?.meta)
}

/// Sends `r` under `o` and returns its response's status and headers
/// with the body still to read: a [`Stream`] (`std::io::Read`, or
/// [`Stream::chunks`]) — a length's or chunks' (or to the connection's
/// end), at most `r.limit` bytes in all, each read within `r.timeout`
/// and all of it within `r.total`.
pub fn open(r: &Request<'_>, o: &Options<'_>) -> Result<Stream, Error> {
    open_with(r, o, Vec::new())
}

/// A `GET` of `range` of `r.url` (whatever `r.method` says), `If-Match:
/// if_match` when given (a strong `ETag`, quotes and all; `*` any).
///
/// - `206`: the bytes of `Content-Range`, checked against what was asked
///   and against the body's length.
/// - `200` (a server that ignores `Range`): the slice cut here, read only
///   as far as its end (a suffix: to the body's end), refused when that is
///   past `r.limit`; [`Ranged::ignored`] says so.
/// - `416`: no bytes, [`Ranged::total`] from `Content-Range: bytes */n`;
///   `412` (the `ETag` no longer `if_match`): no bytes.  Any other
///   status: its body (an error's text), as [`send`] gives it.
///
/// A `200` or `206` whose `ETag` is not `if_match` (a server that ignores
/// `If-Match`) is an error, not data of another version.
pub fn get_range(
    r: &Request<'_>,
    range: Range,
    if_match: Option<&str>,
    o: &Options<'_>,
) -> Result<Ranged, Error> {
    let r = Request {
        method: "GET",
        body: None,
        ..r.clone()
    };
    let spec = range.header().map_err(|e| Error {
        message: format!("GET {}: {e}", r.url),
        transient: false,
    })?;
    let mut extra = vec![("Range".to_string(), spec)];
    if let Some(t) = if_match {
        extra.push(("If-Match".to_string(), t.to_string()));
    }
    let mut s = open_with(&r, o, extra)?;
    let fail = |s: &Stream, m: &dyn std::fmt::Display| Error {
        message: format!("GET {}: {m}", s.meta.url),
        transient: false,
    };
    let status = s.meta.status;
    if matches!(status, 200 | 206)
        && let (Some(want), Some(got)) = (if_match, s.meta.etag())
        && want != "*"
        && !strong_eq(want, got)
    {
        return Err(fail(
            &s,
            &format!("the object changed: ETag {got}, not {want} (If-Match ignored)"),
        ));
    }
    match status {
        206 => {
            let Some((Some((first, last)), total)) =
                s.meta.header("content-range").and_then(content_range)
            else {
                return Err(fail(&s, &"a 206 without a byte range in Content-Range"));
            };
            let fits = match range {
                Range::Span(a, b) => first == a && last <= b,
                Range::From(a) => first == a,
                Range::Last(n) => last - first < n && total.is_none_or(|t| last + 1 == t),
            };
            if !fits || total.is_some_and(|t| last >= t) {
                return Err(fail(
                    &s,
                    &format!("Content-Range {first}-{last} is not the range asked for ({range})"),
                ));
            }
            let len = last - first + 1;
            if len > r.limit as u64 {
                return Err(fail(&s, &"the range is larger than the limit"));
            }
            let length = s.content_length();
            let body = s.read_upto(len)?;
            if (body.len() as u64) != len || length.is_some_and(|l| l != len) {
                return Err(Error {
                    message: format!("GET {}: the body is not the range's length", s.meta.url),
                    transient: true,
                });
            }
            Ok(Ranged {
                meta: s.meta,
                body,
                start: first,
                total,
                ignored: false,
            })
        }
        200 => {
            let known = s.content_length();
            // Where the slice starts and ends (exclusive) in the body, when
            // it can be told before reading.
            let bounds = match (range, known) {
                (Range::Span(a, b), t) => Some((a, t.map_or(b + 1, |t| t.min(b + 1)))),
                (Range::From(a), Some(t)) => Some((a, t)),
                (Range::Last(n), Some(t)) => Some((t.saturating_sub(n), t)),
                (_, None) => None,
            };
            let (start, body, total) = match bounds {
                Some((a, end)) => {
                    if end > r.limit as u64 {
                        return Err(fail(
                            &s,
                            &format!(
                                "the server ignores Range and the slice ends past the limit ({end} bytes)"
                            ),
                        ));
                    }
                    let skipped = s.skip(a)?;
                    let body = if skipped < a {
                        Vec::new()
                    } else {
                        s.read_upto(end.saturating_sub(a))?
                    };
                    let total = known.or_else(|| {
                        // Read to the end: the whole is known.
                        (skipped < a || (body.len() as u64) < end - a)
                            .then_some(skipped + body.len() as u64)
                    });
                    (a, body, total)
                }
                None => {
                    // A suffix (or `a-`) of a body of unknown length: read
                    // it all (within the limit), cut it here.
                    let all = s.read_upto(u64::MAX)?;
                    let t = all.len() as u64;
                    let a = match range {
                        Range::Last(n) => t.saturating_sub(n),
                        Range::From(a) | Range::Span(a, _) => a,
                    };
                    let body = all.get(a.min(t) as usize..).unwrap_or_default().to_vec();
                    (a, body, Some(t))
                }
            };
            Ok(Ranged {
                meta: s.meta,
                body,
                start,
                total,
                ignored: true,
            })
        }
        416 => {
            let total = s
                .meta
                .header("content-range")
                .and_then(content_range)
                .and_then(|(_, t)| t);
            Ok(Ranged {
                meta: s.meta,
                body: Vec::new(),
                start: 0,
                total,
                ignored: false,
            })
        }
        _ => {
            let body = s.read_upto(u64::MAX)?;
            Ok(Ranged {
                meta: s.meta,
                body,
                start: 0,
                total: None,
                ignored: false,
            })
        }
    }
}

/// Whether two entity tags are the same by strong comparison (RFC 9110
/// §8.8.3.2): neither weak, the same characters.
fn strong_eq(a: &str, b: &str) -> bool {
    !a.starts_with("W/") && !b.starts_with("W/") && a.trim() == b.trim()
}

/// `Content-Range: bytes a-b/n` (or `/*`, or `*/n`): the range, and the
/// whole's length when given.
#[allow(clippy::type_complexity)]
fn content_range(v: &str) -> Option<(Option<(u64, u64)>, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    let span = match span.trim() {
        "*" => None,
        s => {
            let (a, b) = s.split_once('-')?;
            let (a, b) = (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?);
            if b < a {
                return None;
            }
            Some((a, b))
        }
    };
    if span.is_none() && total.is_none() {
        return None;
    }
    Some((span, total))
}

/// Which bytes of a representation to ask for (RFC 9110 §14.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    /// `bytes=a-b`: from offset `a` to offset `b`, both included.
    Span(u64, u64),
    /// `bytes=a-`: from offset `a` to the end.
    From(u64),
    /// `bytes=-n`: the last `n` bytes.
    Last(u64),
}

impl Range {
    /// The `Range` header's value (`bytes=…`); an error for an empty
    /// range (`b < a`, `-0`).
    pub fn header(&self) -> Result<String, String> {
        match *self {
            Range::Span(a, b) if b < a || b == u64::MAX => Err(format!("an empty range {a}-{b}")),
            Range::Last(0) => Err("an empty range -0".into()),
            _ => Ok(self.to_string()),
        }
    }
}

impl std::fmt::Display for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Range::Span(a, b) => write!(f, "bytes={a}-{b}"),
            Range::From(a) => write!(f, "bytes={a}-"),
            Range::Last(n) => write!(f, "bytes=-{n}"),
        }
    }
}

/// What [`get_range`] read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranged {
    /// The final response's status, headers and URL.
    pub meta: Meta,
    /// The bytes asked for — fewer at the representation's end — for a
    /// `200` or `206`; none for a `412` or `416`; else the error's body.
    pub body: Vec<u8>,
    /// The offset of `body`'s first byte in the whole.
    pub start: u64,
    /// The whole's length, when the server said it (or it was read).
    pub total: Option<u64>,
    /// The server ignored `Range` and sent the whole (`200`): the slice
    /// was cut here.
    pub ignored: bool,
}

/// A hook that approves a redirect's target, or says why not.
pub type Approve<'a> = &'a dyn Fn(&Url) -> Result<(), String>;

/// A status and headers.
type Head = (u16, Vec<(String, String)>);

/// How redirects and addresses are treated: by [`send_with`], [`open`],
/// [`head`] and [`get_range`] ([`send`] follows none and checks only
/// the plain-HTTP rule).
#[derive(Clone, Copy)]
pub struct Options<'a> {
    /// The most redirects (`301`, `302`, `303`, `307`, `308` with a
    /// `Location`) followed (5 by default); one more is an error.  `0`:
    /// none followed, the `3xx` returned.  A redirect from `https` to
    /// `http` is refused; one to another origin drops `Authorization`,
    /// `Cookie` and `Proxy-Authorization`; a `303` (and a `301` or `302`
    /// of a `POST`) goes on as a `GET` without the body.
    pub redirects: usize,
    /// Asked before each redirect is followed, with its target: an error
    /// refuses it (the request fails, not transient).  The first URL is
    /// the caller's to check.
    pub approve: Option<Approve<'a>>,
    /// Refuse a host any of whose addresses, as resolved, is not public
    /// ([`is_public`]: loopback, private, link-local, shared, multicast,
    /// …) unless `allow` takes it — at the first URL and at every
    /// redirect.  The connection goes to an address so checked, never
    /// resolved again.  On by default.
    pub public_only: bool,
    /// Addresses `public_only` lets through all the same (a test's
    /// loopback, a source on the company's network).
    pub allow: Option<&'a dyn Fn(IpAddr) -> bool>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            redirects: 5,
            approve: None,
            public_only: true,
            allow: None,
        }
    }
}

impl std::fmt::Debug for Options<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("redirects", &self.redirects)
            .field("approve", &self.approve.is_some())
            .field("public_only", &self.public_only)
            .field("allow", &self.allow.is_some())
            .finish()
    }
}

/// Whether `ip` is an address of the public internet — not 0/8,
/// 10/8, 100.64/10 (shared), 127/8, 169.254/16, 172.16/12, 192.0.0/24,
/// 192.168/16, 198.18/15 (benchmarking), 224/4 and above (multicast,
/// reserved, broadcast); not `::`, `::1`, fc00::/7, fe80::/10, fec0::/10,
/// ff00::/8; an IPv4 address inside IPv6 (`::ffff:a.b.c.d`,
/// `::a.b.c.d`, 64:ff9b::/96, 2002::/16) judged as itself.
pub fn is_public(ip: IpAddr) -> bool {
    fn v4(v: std::net::Ipv4Addr) -> bool {
        let [a, b, c, _] = v.octets();
        !(a == 0
            || a == 10
            || a == 127
            || (a == 100 && b & 0xc0 == 64)
            || (a == 169 && b == 254)
            || (a == 172 && b & 0xf0 == 16)
            || (a == 192 && b == 0 && c == 0)
            || (a == 192 && b == 168)
            || (a == 198 && b & 0xfe == 18)
            || a >= 224)
    }
    match ip {
        IpAddr::V4(v) => v4(v),
        IpAddr::V6(v) => {
            let s = v.segments();
            let embedded = |hi: u16, lo: u16| {
                v4(std::net::Ipv4Addr::new(
                    (hi >> 8) as u8,
                    hi as u8,
                    (lo >> 8) as u8,
                    lo as u8,
                ))
            };
            if let Some(m) = v.to_ipv4_mapped() {
                return v4(m);
            }
            if s[..6].iter().all(|&x| x == 0) {
                // `::`, `::1` and the IPv4-compatible ones.
                return embedded(s[6], s[7]);
            }
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6].iter().all(|&x| x == 0) {
                return embedded(s[6], s[7]);
            }
            if s[0] == 0x2002 {
                return embedded(s[1], s[2]);
            }
            !(s[0] & 0xfe00 == 0xfc00
                || s[0] & 0xffc0 == 0xfe80
                || s[0] & 0xffc0 == 0xfec0
                || s[0] & 0xff00 == 0xff00)
        }
    }
}

/// A URL: `http(s)://host[:port]/path?query` (a fragment dropped).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    /// `https`.
    pub tls: bool,
    /// The host: a name, or an address (an IPv6 one without brackets).
    pub host: String,
    /// The port (443 or 80 when not written).
    pub port: u16,
    /// `host[:port]` as written: the `Host` header.
    pub authority: String,
    /// The path and query as sent in the request line (`/` at least).
    pub path: String,
}

impl Url {
    /// Parses `url`: an error for a scheme but `http` and `https`, spaces
    /// or control characters, credentials, a bad port.
    pub fn parse(url: &str) -> Result<Url, String> {
        // Spaces and control characters would go into the request line as
        // they are: another header, or another request.
        if url.chars().any(|c| c <= ' ' || c == '\x7f') {
            return Err("a URL with spaces or control characters".into());
        }
        let (tls, rest) = if let Some(x) = strip_prefix_ci(url, "https://") {
            (true, x)
        } else if let Some(x) = strip_prefix_ci(url, "http://") {
            (false, x)
        } else {
            return Err("not an http(s) URL".into());
        };
        let rest = rest.split('#').next().unwrap_or("");
        let cut = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(cut);
        if authority.contains('@') {
            return Err("credentials in a URL are not taken".into());
        }
        let default = if tls { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or("a bad IPv6 address in a URL")?;
            let port = match after {
                "" => default,
                p => p
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .ok_or("a bad port in a URL")?,
            };
            (h, port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "a bad port in a URL")?),
                None => (authority, default),
            }
        };
        if host.is_empty() {
            return Err("no host in a URL".into());
        }
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        Ok(Url {
            tls,
            host: host.to_string(),
            port,
            authority: authority.to_string(),
            path,
        })
    }

    /// The URL `location` (a redirect's `Location`) names, read against
    /// this one (RFC 3986 §5.2): absolute, scheme-relative (`//host/…`),
    /// absolute-path, query-only or relative-path.
    pub fn join(&self, location: &str) -> Result<Url, String> {
        let location = location.trim();
        if location.contains("://") {
            return Url::parse(location);
        }
        let scheme = if self.tls { "https" } else { "http" };
        if let Some(rest) = location.strip_prefix("//") {
            return Url::parse(&format!("{scheme}://{rest}"));
        }
        let location = location.split('#').next().unwrap_or("");
        let base = self.path.split('?').next().unwrap_or("/");
        let path = if location.is_empty() {
            self.path.clone()
        } else if location.starts_with('/') {
            location.to_string()
        } else if location.starts_with('?') {
            format!("{base}{location}")
        } else {
            let dir = &base[..base.rfind('/').map_or(0, |i| i + 1)];
            format!("{dir}{location}")
        };
        let (p, q) = match path.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (path.as_str(), None),
        };
        let mut p = remove_dots(p);
        if let Some(q) = q {
            p.push('?');
            p.push_str(q);
        }
        Url::parse(&format!("{scheme}://{}{p}", self.authority))
    }

    /// Whether `other` is of the same origin (scheme, host, port).
    pub fn same_origin(&self, other: &Url) -> bool {
        self.tls == other.tls
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.tls { "https" } else { "http" };
        write!(f, "{scheme}://{}{}", self.authority, self.path)
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &s[prefix.len()..])
}

/// A path with its `.` and `..` segments resolved (RFC 3986 §5.2.4).
fn remove_dots(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').collect();
    let n = segments.len();
    for (i, s) in segments.into_iter().enumerate() {
        match s {
            "." => {
                if i == n - 1 {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if i == n - 1 {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let p = out.join("/");
    if p.starts_with('/') {
        p
    } else {
        format!("/{p}")
    }
}

/// A response's status and headers, and the URL that gave it (the last
/// redirect's target).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    /// The status code.
    pub status: u16,
    /// The headers, names as sent.
    pub headers: Vec<(String, String)>,
    /// The URL the response came from.
    pub url: String,
}

impl Meta {
    /// The first header called `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// `Content-Length` (for a `HEAD`, the representation's size).
    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")?.trim().parse().ok()
    }

    /// `ETag`, as sent (quotes and all, `W/` for a weak one).
    pub fn etag(&self) -> Option<&str> {
        self.header("etag").map(str::trim)
    }

    /// `Last-Modified`, as sent (an HTTP date).
    pub fn last_modified(&self) -> Option<&str> {
        self.header("last-modified").map(str::trim)
    }

    /// Whether `Accept-Ranges` says `bytes`.
    pub fn accepts_ranges(&self) -> bool {
        self.header("accept-ranges")
            .is_some_and(|v| v.split(',').any(|u| u.trim().eq_ignore_ascii_case("bytes")))
    }
}

fn find_header<'h>(headers: &'h [(String, String)], name: &str) -> Option<&'h str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// A response whose body is read as it comes ([`open`]): `Read`, or
/// [`Stream::chunks`].  Its reads fail past the limit, at a read's
/// timeout and at the whole call's.
pub struct Stream {
    /// The status, headers and URL.
    pub meta: Meta,
    conn: Conn,
    framing: Framing,
    /// Body bytes given so far.
    seen: u64,
    limit: u64,
    /// `METHOD url`, for messages.
    what: String,
    /// Of a connection kept: its `Host` and `User-Agent`.
    kept: Option<(String, String)>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("meta", &self.meta)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl Stream {
    /// Calls `f` with each piece of the body as it is read, to the end;
    /// how many bytes there were.  An error from `f` stops it.
    pub fn chunks(&mut self, f: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<u64, Error> {
        let mut buf = vec![0u8; 64 << 10];
        let mut n = 0u64;
        loop {
            let k = self.read(&mut buf).map_err(|e| self.error(e))?;
            if k == 0 {
                return Ok(n);
            }
            n += k as u64;
            f(&buf[..k]).map_err(|e| Error {
                message: format!("{}: {e}", self.what),
                transient: false,
            })?;
        }
    }

    /// The rest of the body.
    pub fn bytes(mut self) -> Result<Vec<u8>, Error> {
        self.read_upto(u64::MAX)
    }

    /// The body's length, when its framing says it (`Content-Length`).
    fn content_length(&self) -> Option<u64> {
        match self.framing {
            Framing::Length(_) => self.meta.content_length(),
            _ => None,
        }
    }

    /// At most `n` more bytes of the body.
    fn read_upto(&mut self, n: u64) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        while (out.len() as u64) < n {
            let want = (n - out.len() as u64).min(buf.len() as u64) as usize;
            let k = self.read(&mut buf[..want]).map_err(|e| self.error(e))?;
            if k == 0 {
                break;
            }
            out.extend_from_slice(&buf[..k]);
        }
        Ok(out)
    }

    /// Reads and drops `n` bytes of the body (fewer at its end): how many.
    fn skip(&mut self, n: u64) -> Result<u64, Error> {
        let mut buf = vec![0u8; 64 << 10];
        let mut done = 0u64;
        while done < n {
            let want = (n - done).min(buf.len() as u64) as usize;
            let k = self.read(&mut buf[..want]).map_err(|e| self.error(e))?;
            if k == 0 {
                break;
            }
            done += k as u64;
        }
        Ok(done)
    }

    /// The connection for another request, once the body was read to its
    /// end and the server keeps it open.
    pub fn again(self) -> Option<Kept> {
        let (authority, agent) = self.kept?;
        let closes = (self.meta.headers.iter())
            .any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"));
        let ended = matches!(self.framing, Framing::Done | Framing::Length(0));
        // (Bytes nobody asked for: not to be the next answer.)
        let clean = self.conn.pos == self.conn.end;
        (ended && clean && !closes).then_some(Kept {
            conn: self.conn,
            authority,
            agent,
        })
    }

    fn error(&self, e: std::io::Error) -> Error {
        Error {
            transient: !is_too_large(&e),
            message: format!("{}: {e}", self.what),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = match &mut self.framing {
            Framing::Done => return Ok(0),
            Framing::Length(0) => {
                self.framing = Framing::Done;
                return Ok(0);
            }
            Framing::Length(left) => {
                let want = (*left).min(buf.len() as u64) as usize;
                let k = self.conn.read_some(&mut buf[..want])?;
                if k == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "a truncated response",
                    ));
                }
                *left -= k as u64;
                k
            }
            Framing::Close => {
                let k = self.conn.read_some(buf)?;
                if k == 0 {
                    // (The connection's end too.)
                    self.framing = Framing::Done;
                    self.kept = None;
                    return Ok(0);
                }
                k
            }
            Framing::Chunked { left, started } => {
                if *left == 0 {
                    if *started {
                        // The CRLF after a chunk's data.
                        if !self.conn.line(2)?.is_empty() {
                            return Err(bad_chunk());
                        }
                    }
                    *started = true;
                    let line = self.conn.line(1024)?;
                    let size = line.split(';').next().unwrap_or("").trim();
                    if size.is_empty() || size.len() > 16 {
                        return Err(bad_chunk());
                    }
                    let size = u64::from_str_radix(size, 16).map_err(|_| bad_chunk())?;
                    if size == 0 {
                        // Trailers, to the empty line.
                        for _ in 0..100 {
                            if self.conn.line(8192)?.is_empty() {
                                self.framing = Framing::Done;
                                return Ok(0);
                            }
                        }
                        return Err(bad_chunk());
                    }
                    *left = size;
                }
                let want = (*left).min(buf.len() as u64) as usize;
                let k = self.conn.read_some(&mut buf[..want])?;
                if k == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "a truncated chunk",
                    ));
                }
                *left -= k as u64;
                k
            }
        };
        self.seen += n as u64;
        if self.seen > self.limit {
            self.framing = Framing::Done;
            return Err(std::io::Error::other(TooLarge));
        }
        Ok(n)
    }
}

fn bad_chunk() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "a bad chunk")
}

/// The error past a response's size limit: not transient.
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the response is too large")
    }
}

impl std::error::Error for TooLarge {}

fn is_too_large(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|x| x.is::<TooLarge>())
}

/// How a body ends.
enum Framing {
    /// No body (a `HEAD`'s, a `204`'s, a `304`'s), or read to its end.
    Done,
    /// `Content-Length`: the bytes left.
    Length(u64),
    /// Chunks: the bytes left of this one; whether one was begun.
    Chunked { left: u64, started: bool },
    /// To the connection's end.
    Close,
}

/// A connection's reading side, buffered, its waits bounded.
struct Conn {
    io: Box<dyn Io>,
    /// The same socket, to shorten each read's wait as the deadline nears.
    ctl: Option<TcpStream>,
    buf: Box<[u8]>,
    pos: usize,
    end: usize,
    timeout: Duration,
    deadline: Option<Instant>,
}

impl Conn {
    /// Reads more into the buffer: false at the connection's end.
    fn fill(&mut self) -> std::io::Result<bool> {
        loop {
            if let Some(d) = self.deadline {
                if Instant::now() >= d {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the response took longer than the call may",
                    ));
                }
                if let Some(c) = &self.ctl {
                    c.set_read_timeout(Some(within(self.timeout, self.deadline)))?;
                }
            }
            match self.io.read(&mut self.buf) {
                Ok(n) => {
                    self.pos = 0;
                    self.end = n;
                    return Ok(n > 0);
                }
                // A TLS peer that closes without close_notify: what was
                // read is checked by its length or chunks.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // A read's timeout (`EAGAIN` on Unix), at the deadline or not.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    let why = if self.deadline.is_some_and(|d| Instant::now() >= d) {
                        "the response took longer than the call may"
                    } else {
                        "the server stopped answering"
                    };
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, why));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Up to `out.len()` bytes: 0 at the connection's end.
    fn read_some(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos == self.end && !self.fill()? {
            return Ok(0);
        }
        let k = out.len().min(self.end - self.pos);
        out[..k].copy_from_slice(&self.buf[self.pos..self.pos + k]);
        self.pos += k;
        Ok(k)
    }

    /// A line without its `\r\n` (or `\n`), at most `max` bytes.
    fn line(&mut self, max: usize) -> std::io::Result<String> {
        let mut out = Vec::new();
        loop {
            if self.pos == self.end && !self.fill()? {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "a truncated response",
                ));
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if b == b'\n' {
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return String::from_utf8(out).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "a bad HTTP response")
                });
            }
            out.push(b);
            if out.len() > max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "a line of the response too long",
                ));
            }
        }
    }

    /// A response's status line and headers (an interim `1xx` passed
    /// over), at most 64 KiB of them.
    fn head(&mut self) -> std::io::Result<Head> {
        let bad = |m: String| std::io::Error::new(std::io::ErrorKind::InvalidData, m);
        let mut interim = 0;
        loop {
            let mut status_line = self.line(8192)?;
            // (Stray CRLFs before the status line.)
            for _ in 0..4 {
                if !status_line.is_empty() {
                    break;
                }
                status_line = self.line(8192)?;
            }
            if !status_line.starts_with("HTTP/") {
                return Err(bad("no HTTP response".into()));
            }
            let status = status_line
                .split(' ')
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| bad(format!("a bad status line: {status_line}")))?;
            let mut budget = 64usize << 10;
            let mut headers = Vec::new();
            loop {
                let l = self.line(budget)?;
                if l.is_empty() {
                    break;
                }
                budget = budget
                    .checked_sub(l.len() + 2)
                    .ok_or_else(|| bad("the response's headers are too long".into()))?;
                if headers.len() >= 1000 {
                    return Err(bad("too many headers in the response".into()));
                }
                if let Some((k, v)) = l.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            if (100..200).contains(&status) && status != 101 {
                interim += 1;
                if interim > 10 {
                    return Err(bad("too many interim responses".into()));
                }
                continue;
            }
            return Ok((status, headers));
        }
    }
}

/// A stream to a server, plain or encrypted: what [`Kept`] speaks over.
pub trait Io: Read + Write + Send {}

impl<T: Read + Write + Send> Io for T {}

/// A connection the caller made — its address, its encryption and its
/// timeouts are the caller's — for one request after another, each once
/// the answer before it was read ([`Stream::again`]).
pub struct Kept {
    conn: Conn,
    authority: String,
    agent: String,
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept")
            .field("authority", &self.authority)
            .finish_non_exhaustive()
    }
}

impl Kept {
    /// Over `io`, to the server the `Host` header calls `authority`.
    pub fn over(io: Box<dyn Io>, authority: &str, agent: &str) -> Kept {
        Kept {
            conn: Conn {
                io,
                ctl: None,
                buf: vec![0u8; 16 << 10].into_boxed_slice(),
                pos: 0,
                end: 0,
                timeout: Duration::ZERO,
                deadline: None,
            },
            authority: authority.to_string(),
            agent: agent.to_string(),
        }
    }

    /// Sends `method path` and reads the head of its answer, whatever its
    /// status; the body, at most `limit` bytes, is still to read.  No
    /// redirect is followed.
    pub fn send(
        mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: u64,
    ) -> Result<Stream, Error> {
        let what = format!("{method} {}", path.split('?').next().unwrap_or_default());
        let fail = |m: String, transient: bool| Error {
            message: format!("{what}: {m}"),
            transient,
        };
        let bad = |s: &str| s.contains(['\r', '\n']);
        if !path.starts_with('/') || path.contains(|c: char| c.is_ascii_control() || c == ' ') {
            return Err(fail("a bad path".into(), false));
        }
        if let Some((k, _)) = headers
            .iter()
            .find(|(k, v)| bad(k) || k.contains(':') || bad(v))
        {
            return Err(fail(format!("a bad header {k}"), false));
        }
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\n",
            self.authority, self.agent
        );
        for (k, v) in headers {
            request.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            request.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        request.push_str("\r\n");
        let mut request = request.into_bytes();
        request.extend_from_slice(body.unwrap_or_default());
        let conn = &mut self.conn;
        let (status, headers) = (conn.io.write_all(&request))
            .and_then(|()| conn.io.flush())
            .and_then(|()| conn.head())
            .map_err(|e| fail(e.to_string(), true))?;
        let framing = framing(method, status, &headers).map_err(|e| fail(e, true))?;
        Ok(Stream {
            meta: Meta {
                status,
                headers,
                url: path.to_string(),
            },
            kept: Some((self.authority, self.agent)),
            conn: self.conn,
            framing,
            seen: 0,
            limit,
            what,
        })
    }
}

/// `timeout`, or less when `deadline` is nearer (never zero: a zero
/// timeout is no timeout to a socket).
fn within(timeout: Duration, deadline: Option<Instant>) -> Duration {
    let left = deadline.map_or(timeout, |d| d.saturating_duration_since(Instant::now()));
    timeout.min(left).max(Duration::from_millis(1))
}

/// The addresses of `url`'s host: an address as it is, a name resolved
/// on a thread of its own so the wait is bounded too.
fn resolve(url: &Url, wait: Duration) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = url.host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, url.port)]);
    }
    let (host, port) = (url.host.clone(), url.port);
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("nucleus-http-dns".into())
        .spawn(move || {
            let r = (host.as_str(), port)
                .to_socket_addrs()
                .map(|a| a.collect::<Vec<_>>())
                .map_err(|e| e.to_string());
            let _ = tx.send(r);
        });
    if spawned.is_err() {
        return (url.host.as_str(), port)
            .to_socket_addrs()
            .map(|a| a.collect())
            .map_err(|e| e.to_string());
    }
    match rx.recv_timeout(wait) {
        Ok(r) => r,
        Err(_) => Err(format!("resolving {} took longer than {wait:?}", url.host)),
    }
}

/// One exchange: `method url` sent, the response's head read.
#[allow(clippy::too_many_arguments)]
fn exchange(
    r: &Request<'_>,
    o: &Options<'_>,
    url: &Url,
    method: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    deadline: Option<Instant>,
) -> Result<(Head, Conn), Error> {
    let fail = |e: &dyn std::fmt::Display, transient: bool| Error {
        message: format!("{method} {url}: {e}"),
        transient,
    };
    let addrs = resolve(url, within(r.timeout, deadline)).map_err(|e| fail(&e, true))?;
    if addrs.is_empty() {
        return Err(fail(&"no address", true));
    }
    if o.public_only
        && let Some(a) = addrs
            .iter()
            .find(|a| !is_public(a.ip()) && !o.allow.is_some_and(|f| f(a.ip())))
    {
        let what = if url.host.parse::<IpAddr>().is_ok() {
            format!("{} is not a public address", a.ip())
        } else {
            format!("{} is {}, not a public address", url.host, a.ip())
        };
        return Err(fail(&what, false));
    }
    if !url.tls && !addrs.iter().all(|a| on_this_host(a.ip())) {
        return Err(fail(
            &"plain HTTP only to a loopback or link-local address; use https",
            false,
        ));
    }
    let mut last = None;
    let mut tcp = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, within(r.timeout, deadline)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        fail(
            &last.map_or("no address".to_string(), |e| e.to_string()),
            true,
        )
    })?;
    tcp.set_read_timeout(Some(within(r.timeout, deadline)))
        .and_then(|()| tcp.set_write_timeout(Some(within(r.timeout, deadline))))
        .map_err(|e| fail(&e, true))?;
    let ctl = tcp.try_clone().map_err(|e| fail(&e, true))?;
    let _ = tcp.set_nodelay(true);
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n",
        url.path, url.authority, r.agent
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");
    let mut request = head.into_bytes();
    if let Some(b) = body {
        request.extend_from_slice(b);
    }
    let io: Box<dyn Io> = if url.tls {
        let name = rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|e| fail(&e, false))?;
        let conn =
            rustls::ClientConnection::new(tls_config(), name).map_err(|e| fail(&e, false))?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        s.write_all(&request).map_err(|e| fail(&e, true))?;
        Box::new(s)
    } else {
        let mut s = tcp;
        s.write_all(&request).map_err(|e| fail(&e, true))?;
        Box::new(s)
    };
    let mut conn = Conn {
        io,
        ctl: Some(ctl),
        buf: vec![0u8; 16 << 10].into_boxed_slice(),
        pos: 0,
        end: 0,
        timeout: r.timeout,
        deadline,
    };
    let (status, headers) = conn.head().map_err(|e| fail(&e, true))?;
    Ok(((status, headers), conn))
}

/// How the body of a response to `method` with `status` and `headers`
/// ends.
fn framing(method: &str, status: u16, headers: &[(String, String)]) -> Result<Framing, String> {
    if method.eq_ignore_ascii_case("HEAD") || matches!(status, 204 | 304) || status < 200 {
        return Ok(Framing::Done);
    }
    if let Some(te) = find_header(headers, "transfer-encoding") {
        return if te
            .rsplit(',')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("chunked"))
        {
            Ok(Framing::Chunked {
                left: 0,
                started: false,
            })
        } else {
            Ok(Framing::Close)
        };
    }
    match find_header(headers, "content-length") {
        Some(l) => l
            .trim()
            .parse::<u64>()
            .map(Framing::Length)
            .map_err(|_| format!("a bad Content-Length: {l}")),
        None => Ok(Framing::Close),
    }
}

/// [`open`] with `extra` headers besides `r.headers`.
fn open_with(
    r: &Request<'_>,
    o: &Options<'_>,
    extra: Vec<(String, String)>,
) -> Result<Stream, Error> {
    let deadline = r.total.map(|t| Instant::now() + t);
    let mut url = Url::parse(r.url).map_err(|e| Error {
        message: if e.contains("control") {
            format!("{}: {e}", r.method)
        } else {
            format!("{} {}: {e}", r.method, r.url)
        },
        transient: false,
    })?;
    let mut headers: Vec<(String, String)> = r
        .headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .chain(extra)
        .collect();
    if let Some((k, _)) = headers
        .iter()
        .find(|(k, v)| k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']))
    {
        return Err(Error {
            message: format!("{} {url}: a bad header {k}", r.method),
            transient: false,
        });
    }
    let mut method = r.method.to_string();
    let mut body = r.body;
    let mut hops = 0;
    loop {
        let ((status, got), conn) = exchange(r, o, &url, &method, &headers, body, deadline)?;
        let refuse = |m: String| Error {
            message: format!("{method} {url}: {m}"),
            transient: false,
        };
        if o.redirects > 0
            && matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = find_header(&got, "location")
        {
            hops += 1;
            if hops > o.redirects {
                return Err(refuse(format!("more than {} redirects", o.redirects)));
            }
            let next = url
                .join(location)
                .map_err(|e| refuse(format!("a redirect to {location:?}: {e}")))?;
            if url.tls && !next.tls {
                return Err(refuse(format!("a redirect from https to {next}")));
            }
            if let Some(approve) = o.approve {
                approve(&next)
                    .map_err(|e| refuse(format!("the redirect to {next} refused: {e}")))?;
            }
            if !url.same_origin(&next) {
                headers.retain(|(k, _)| {
                    !["authorization", "cookie", "proxy-authorization"]
                        .iter()
                        .any(|n| k.eq_ignore_ascii_case(n))
                });
            }
            if (status == 303 || (matches!(status, 301 | 302) && method == "POST"))
                && method != "HEAD"
            {
                method = "GET".into();
                body = None;
            }
            url = next;
            continue;
        }
        let framing = framing(&method, status, &got).map_err(|e| Error {
            message: format!("{method} {url}: {e}"),
            transient: true,
        })?;
        return Ok(Stream {
            meta: Meta {
                status,
                headers: got,
                url: url.to_string(),
            },
            conn,
            framing,
            seen: 0,
            limit: r.limit as u64,
            what: format!("{method} {url}"),
            kept: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A response from its bytes, read as a connection's are (a small
    /// buffer, so lines and chunks span its refills).
    fn parse(raw: &[u8]) -> Result<Response, String> {
        let mut conn = Conn {
            io: Box::new(std::io::Cursor::new(raw.to_vec())),
            ctl: None,
            buf: vec![0u8; 7].into_boxed_slice(),
            pos: 0,
            end: 0,
            timeout: Duration::from_secs(1),
            deadline: None,
        };
        let (status, headers) = conn.head().map_err(|e| e.to_string())?;
        let framing = framing("GET", status, &headers)?;
        let s = Stream {
            meta: Meta {
                status,
                headers: headers.clone(),
                url: String::new(),
            },
            conn,
            framing,
            seen: 0,
            limit: 1 << 20,
            what: "GET test".into(),
            kept: None,
        };
        let body = s.bytes().map_err(|e| e.message)?;
        Ok(Response {
            status,
            headers,
            body,
        })
    }

    /// Two answers on one connection; none after bytes too many, or one
    /// that closes it.
    #[test]
    fn a_connection_kept() {
        struct Said(std::io::Cursor<Vec<u8>>, Arc<Mutex<Vec<u8>>>);
        impl Read for Said {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                // (As a socket: an answer at a time.)
                let at = self.0.position() as usize;
                let rest = &self.0.get_ref()[at..];
                let n = (rest.windows(4).skip(1)).position(|w| w == b"HTTP");
                let n = n.map_or(rest.len(), |n| n + 1).min(b.len());
                self.0.read(&mut b[..n])
            }
        }
        impl Write for Said {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let over = |raw: &str| {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let io = Said(std::io::Cursor::new(raw.into()), Arc::clone(&sent));
            (Kept::over(Box::new(io), "db:1", "t"), sent)
        };
        let ask = |k: Kept| {
            let mut s = k.send("POST", "/q?a=1", &[("X-A", "b")], Some(b"hi"), 99)?;
            Ok::<_, Error>((s.read_upto(u64::MAX)?, s.again()))
        };
        let one = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nab";
        let two = "HTTP/1.1 500 No\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nc\r\n0\r\n\r\n";
        let (k, sent) = over(&format!("{one}{two}{one}x"));
        let (b, k) = ask(k).unwrap();
        assert_eq!(b, b"ab");
        let (b, k) = ask(k.unwrap()).unwrap();
        assert_eq!(b, b"c");
        assert!(ask(k.unwrap()).unwrap().1.is_none());
        let sent = String::from_utf8(sent.lock().unwrap().clone()).unwrap();
        let request = "POST /q?a=1 HTTP/1.1\r\nHost: db:1\r\nUser-Agent: t\r\nX-A: b\r\n\
                       Content-Length: 2\r\n\r\nhi";
        assert_eq!(sent, request.repeat(3));
        for last in [
            "HTTP/1.1 200 OK\r\nConnection: Close\r\nContent-Length: 1\r\n\r\na",
            "HTTP/1.1 200 OK\r\n\r\na",
        ] {
            let (b, k) = ask(over(last).0).unwrap();
            assert!(b == b"a" && k.is_none(), "{last}");
        }
        assert!(ask(over("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na").0).is_err());
        let k = over(one).0;
        assert!(k.send("GET", "/a b", &[], None, 9).is_err());
        let k = over(one).0;
        assert!(k.send("GET", "/a", &[("A", "b\r\nC: d")], None, 9).is_err());
    }

    #[test]
    fn responses() {
        let r = parse(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}extra").unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"{}"[..]));
        let r = parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{\"\r\n3;x\r\na\":\r\n2\r\n1}\r\n0\r\n\r\n").unwrap();
        // A chunk size near usize::MAX: refused, not wrapped.
        assert!(
            parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n0\r\n\r\n")
                .is_err()
        );
        assert_eq!(r.body, b"{\"a\":1}");
        let r =
            parse(b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        assert_eq!(r.status, 429);
        assert_eq!(r.retry_after(), Some(Duration::from_secs(7)));
        assert!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}").is_err());
        assert!(parse(b"garbage").is_err());
        // An interim response passed over; a HEAD's length is no body.
        let r = parse(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n").unwrap();
        assert_eq!((r.status, r.body.len()), (204, 0));
        assert!(matches!(
            framing("HEAD", 200, &[("Content-Length".into(), "10".into())]),
            Ok(Framing::Done)
        ));
    }

    #[test]
    fn public_addresses() {
        for (ip, public) in [
            ("8.8.8.8", true),
            ("1.1.1.1", true),
            ("2606:4700::1111", true),
            ("0.1.2.3", false),
            ("10.1.2.3", false),
            ("100.64.0.1", false),
            ("100.128.0.1", true),
            ("127.0.0.1", false),
            ("169.254.169.254", false),
            ("172.16.0.1", false),
            ("172.31.255.255", false),
            ("172.32.0.1", true),
            ("192.168.1.1", false),
            ("224.0.0.1", false),
            ("255.255.255.255", false),
            ("::", false),
            ("::1", false),
            ("fc00::1", false),
            ("fdff::1", false),
            ("fe80::1", false),
            ("ff02::1", false),
            ("::ffff:10.0.0.1", false),
            ("::ffff:127.0.0.1", false),
            ("::ffff:8.8.8.8", true),
            ("64:ff9b::a00:1", false),
            ("2002:c0a8:101::1", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }

    #[test]
    fn urls() {
        let u = Url::parse("https://Example.com:8443/a/b/c?x=1#frag").unwrap();
        assert_eq!(
            (
                u.tls,
                u.host.as_str(),
                u.port,
                u.authority.as_str(),
                u.path.as_str()
            ),
            (true, "Example.com", 8443, "Example.com:8443", "/a/b/c?x=1")
        );
        let v6 = Url::parse("http://[::1]:9000").unwrap();
        assert_eq!(
            (v6.host.as_str(), v6.port, v6.path.as_str()),
            ("::1", 9000, "/")
        );
        assert_eq!(Url::parse("http://h?q").unwrap().path, "/?q");
        assert!(Url::parse("https://h:x/").is_err());
        assert!(Url::parse("https:///").is_err());
        for (loc, want) in [
            ("https://o.example/z", "https://o.example/z"),
            ("//cdn.example/f", "https://cdn.example/f"),
            ("/root", "https://Example.com:8443/root"),
            ("d", "https://Example.com:8443/a/b/d"),
            // (`..` as `%UP%`: the boundary check reads paths in strings.)
            ("%UP%/d?y=2", "https://Example.com:8443/a/d?y=2"),
            ("./%UP%/%UP%/%UP%/d", "https://Example.com:8443/d"),
            ("?y=2", "https://Example.com:8443/a/b/c?y=2"),
        ] {
            let loc = loc.replace("%UP%", "..");
            assert_eq!(u.join(&loc).unwrap().to_string(), want, "{loc}");
        }
        assert!(u.join("ftp://x/").is_err());
        assert!(u.same_origin(&u.join("/x").unwrap()));
        assert!(!u.same_origin(&u.join("//other/").unwrap()));
    }

    #[test]
    fn ranges_and_content_ranges() {
        assert_eq!(Range::Span(0, 99).header().unwrap(), "bytes=0-99");
        assert_eq!(Range::From(7).header().unwrap(), "bytes=7-");
        assert_eq!(Range::Last(5).header().unwrap(), "bytes=-5");
        assert!(Range::Span(5, 4).header().is_err());
        assert!(Range::Last(0).header().is_err());
        assert_eq!(
            content_range("bytes 0-99/1234"),
            Some((Some((0, 99)), Some(1234)))
        );
        assert_eq!(content_range("bytes 5-9/*"), Some((Some((5, 9)), None)));
        assert_eq!(content_range("bytes */1234"), Some((None, Some(1234))));
        assert_eq!(content_range("bytes 9-5/10"), None);
        assert_eq!(content_range("items 0-1/2"), None);
        assert!(strong_eq("\"a\"", "\"a\""));
        assert!(!strong_eq("W/\"a\"", "W/\"a\""));
        assert!(!strong_eq("\"a\"", "\"b\""));
    }

    #[test]
    fn trusted_authorities_are_certificates() {
        assert!(trust_pem(b"").unwrap_err().contains("no certificate"));
        assert!(trust_pem(b"not a pem at all").is_err());
        let junk = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(trust_pem(junk).is_err());
    }

    #[test]
    fn plain_http_stays_on_this_host() {
        for (ip, ok) in [
            ("127.0.0.1", true),
            ("169.254.169.254", true),
            ("::1", true),
            ("fe80::1", true),
            ("10.0.0.1", false),
            ("8.8.8.8", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(on_this_host(ip.parse().unwrap()), ok, "{ip}");
        }
        let e = send(&Request {
            url: "http://10.0.0.1/",
            ..Default::default()
        })
        .unwrap_err();
        assert!(e.message.contains("use https"), "{}", e.message);
    }

    #[test]
    fn refusals() {
        let e = send(&Request {
            url: "ftp://x/",
            ..Default::default()
        })
        .unwrap_err();
        assert!(!e.transient);
        let e = send(&Request {
            url: "https://user:pw@example.com/",
            ..Default::default()
        })
        .unwrap_err();
        assert!(!e.transient && e.message.contains("credentials"));
        let e = send(&Request {
            url: "http://127.0.0.1:1/",
            headers: &[("X", "a\r\nInjected: 1")],
            ..Default::default()
        })
        .unwrap_err();
        assert!(!e.transient); // Nor in the URL, which goes into the request line.
        for url in ["http://127.0.0.1:1/a b", "http://127.0.0.1:1/a\r\nX: 1"] {
            let e = send(&Request {
                url,
                ..Default::default()
            })
            .unwrap_err();
            assert!(!e.transient && e.message.contains("control"), "{url}");
        }
    }

    #[test]
    fn a_loopback_round_trip() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.ends_with(b"ping") {
                let n = s.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 201 Created\r\nX-Echo: yes\r\nContent-Length: 4\r\n\r\npong")
                .unwrap();
            String::from_utf8(got).unwrap()
        });
        let url = format!("http://{addr}/v1/x");
        let r = send(&Request {
            method: "POST",
            url: &url,
            headers: &[("Content-Type", "text/plain")],
            body: Some(b"ping"),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            (r.status, r.header("x-echo"), r.body.as_slice()),
            (201, Some("yes"), &b"pong"[..])
        );
        let sent = server.join().unwrap();
        assert!(sent.starts_with("POST /v1/x HTTP/1.1\r\n"), "{sent}");
        assert!(sent.contains("Content-Length: 4\r\n"));
    }

    /// A server that sends a byte now and then, each well within a read's
    /// timeout, is cut off at the whole call's.
    #[test]
    fn a_dripping_server_is_cut_off() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            for b in b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n"
                .iter()
                .cycle()
                .take(400)
            {
                if s.write_all(&[*b]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let url = format!("http://{addr}/");
        let t = Instant::now();
        let e = send(&Request {
            url: &url,
            timeout: Duration::from_secs(5),
            total: Some(Duration::from_millis(600)),
            ..Default::default()
        })
        .unwrap_err();
        let took = t.elapsed();
        assert!(e.transient && e.message.contains("longer"), "{}", e.message);
        assert!(took < Duration::from_secs(2), "{took:?}");
        drop(server);
    }
}
