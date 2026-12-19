// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `http_json`: an HTTP JSON API as a table (PLAN.md §M24 X10).
//!
//! ```sql
//! SELECT * FROM read_http_json('https://api.example/items', path => 'data');
//! CREATE SERVER gh FOREIGN DATA WRAPPER http_json
//!     OPTIONS (base_url 'https://api.github.com', secret 'gh_token');
//! CREATE FOREIGN TABLE issues (owner text, repo text, number bigint, title text, state text)
//!     SERVER gh OPTIONS (url '/repos/{owner}/{repo}/issues', params 'owner, repo, state?');
//! SELECT number, title FROM issues WHERE owner = 'rust-lang' AND repo = 'rust' LIMIT 10;
//! ```
//!
//! - **Rows** are the items at `path` in each answer (as the `json`
//!   connector finds them; `null` there is an empty page), typed the same
//!   way when the columns are sampled.
//! - **Pages** (`pagination`): `link` (the default: RFC 8288's `Link:
//!   <…>; rel="next"`), `cursor` (the value at `next_path` — a URL is
//!   followed, anything else sent back as `cursor_param`), `offset`
//!   (`offset_param`, `limit_param`, `page_size`; a short page is the
//!   last), `page` (`page_param` from `page_start`; an empty page, or a
//!   short one when `page_size` is given, is the last) or `none`.  At most
//!   `max_pages` pages a binding (an error past it, never rows silently
//!   missing), within the statement's time; a `LIMIT` stops fetching.
//! - **Key columns** (`params 'owner, repo, state?'`, after Steampipe's
//!   key columns): a column whose `=` or `IN` becomes a parameter — in
//!   the URL where it names it (`{owner}`), else in its query
//!   (`column=name` renames it there).  `?` marks an optional one; a
//!   required one without a value is an error naming it (`42P10`).  An
//!   `IN` is one request a value (or one parameter joined by
//!   `list_separator`); an item without the key column gets the value it
//!   was asked for.
//! - **Every** condition is checked on the rows here, so each is exact and
//!   a `LIMIT` reaches the connector.
//! - **POST** (`method 'POST'`, `body '{"q": {q}, "after": {cursor}}'`):
//!   a key column's `{name}` in the body is its value as JSON there (not
//!   in the query), and so is a page's parameter (`{cursor}`, `{offset}`,
//!   `{limit}`, `{page}` — the names `cursor_param` and the others give;
//!   `null` on the first page).
//! - **Retries**: an answer `429`, `502`, `503` or `504`, or (a GET) a
//!   connection that fails, is asked again — `retries` times (3), after
//!   its `Retry-After` (seconds or a date) or 0.5 s, 1 s, 2 s, … — never
//!   waiting past `retry_max_wait_ms` (30 s) a time nor the statement's
//!   end.
//! - **Cache** (`cache_ttl_ms`): an answer kept that long, by its method,
//!   URL, body and credential, so a statement run again within it asks
//!   nothing (512 answers or 64 MiB at most, the oldest going).
//! - **Credentials**: the secret as `Authorization: Bearer …`, or as is in
//!   the header `header_name` names (an API key); never sent to another
//!   origin than the API's — a next page or a redirect there is refused.
//!   Every URL fetched, each page and each redirect, is checked against
//!   the database's `external_urls`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use nucleus_sql::ext::foreign::{
    Conjunct, Connector, Context, Location, Op, Options, Request, Rows, SourceColumn, Support,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use super::{Access, Filtered, Json, SAMPLE_ROWS, io, json_columns, json_row};

/// The most bytes one answer may have.
const PAGE_LIMIT: usize = 256 << 20;
/// The most key bindings (requests' series) one read makes.
const MAX_BINDINGS: usize = 1000;
/// Pages a binding reads at most, by default.
const MAX_PAGES: u64 = 1000;
/// Items a page asks for (`offset` pagination), by default.
const PAGE_SIZE: u64 = 100;
/// Answers asked again at most, by default.
const RETRIES: u64 = 3;
/// The longest wait before asking again, by default (milliseconds).
const MAX_WAIT_MS: u64 = 30_000;
/// Answers the cache keeps at most.
const CACHE_ENTRIES: usize = 512;
/// The bytes of the answers the cache keeps at most.
const CACHE_BYTES: usize = 64 << 20;

/// How the next page is found.
#[derive(Clone, Debug, PartialEq)]
enum Paging {
    None,
    Link,
    Cursor {
        next_path: String,
        param: String,
    },
    Offset {
        offset_param: String,
        limit_param: String,
        size: u64,
    },
    Page {
        param: String,
        start: u64,
        /// `limit_param` and `page_size`, when the size is given.
        size: Option<(String, u64)>,
    },
}

/// A key column: bound from the filters, sent as a parameter.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Param {
    pub(super) column: String,
    /// Its name in the URL (`{name}`) or the query.
    pub(super) name: String,
    pub(super) optional: bool,
}

/// The options, read.
#[derive(Clone, Debug)]
struct Api {
    /// The URL (its template), when the options give one.
    url: Option<String>,
    path: Option<String>,
    paging: Paging,
    max_pages: u64,
    params: Vec<Param>,
    list_separator: Option<String>,
    /// The header the secret goes in as it is (else `Authorization:
    /// Bearer`).
    header: Option<String>,
    not_found_empty: bool,
    declared: Option<Vec<SourceColumn>>,
    /// `POST` (else `GET`).
    post: bool,
    /// The body's template (`POST`).
    body: Option<String>,
    content_type: String,
    retries: u64,
    max_wait: Duration,
    cache_ttl: Option<Duration>,
}

fn text_option(o: &Options, name: &str, default: &str) -> String {
    o.get(name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

fn is_http(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

impl Api {
    fn of(o: &Options) -> Result<Api> {
        let url = match o
            .get("location")
            .or_else(|| o.get("url"))
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            Some(u) if is_http(u) => Some(u.to_string()),
            Some(u) => match o.get("base_url").map(str::trim).filter(|b| !b.is_empty()) {
                Some(b) => Some(format!(
                    "{}/{}",
                    b.trim_end_matches('/'),
                    u.trim_start_matches('/')
                )),
                None => {
                    return Err(Error::invalid_parameter(format!(
                        "http_json reads an http(s) URL, not \"{u}\""
                    ))
                    .with_hint("give a whole URL, or a path with the server's base_url"));
                }
            },
            None => None,
        };
        if let Some(b) = o.get("base_url")
            && !is_http(b.trim())
        {
            return Err(Error::invalid_parameter(format!(
                "option base_url must be an http(s) URL, not \"{b}\""
            )));
        }
        if let Some(u) = &url {
            nucleus_http::Url::parse(&u.replace(['{', '}'], ""))
                .map_err(|e| Error::invalid_parameter(format!("{u}: {e}")))?;
        }
        let size = o.number("page_size", 1..=1_000_000)?;
        let paging = match text_option(o, "pagination", "link")
            .to_ascii_lowercase()
            .as_str()
        {
            "none" => Paging::None,
            "link" => Paging::Link,
            "cursor" => Paging::Cursor {
                next_path: o
                    .get("next_path")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| {
                        Error::invalid_parameter(
                            "pagination 'cursor' needs next_path: where the next cursor is in an answer",
                        )
                        .with_hint("next_path 'meta.next_cursor'")
                    })?
                    .to_string(),
                param: text_option(o, "cursor_param", "cursor"),
            },
            "offset" => Paging::Offset {
                offset_param: text_option(o, "offset_param", "offset"),
                limit_param: text_option(o, "limit_param", "limit"),
                size: size.unwrap_or(PAGE_SIZE),
            },
            "page" => Paging::Page {
                param: text_option(o, "page_param", "page"),
                start: o.number("page_start", 0..=1_000_000)?.unwrap_or(1),
                size: size.map(|s| (text_option(o, "limit_param", "per_page"), s)),
            },
            other => {
                return Err(Error::invalid_parameter(format!(
                    "pagination must be link, cursor, offset, page or none, not \"{other}\""
                )));
            }
        };
        let params = match o.get("params") {
            Some(p) => params(p)?,
            None => Vec::new(),
        };
        if let Some(u) = &url {
            let mut rest = u.as_str();
            while let Some(i) = rest.find('{') {
                let Some(j) = rest[i..].find('}') else {
                    return Err(Error::invalid_parameter(format!(
                        "{u}: a {{ without its }}"
                    )));
                };
                let name = &rest[i + 1..i + j];
                match params.iter().find(|p| p.name == name) {
                    None => {
                        return Err(Error::invalid_parameter(format!(
                            "{u}: {{{name}}} is no key column's"
                        ))
                        .with_hint(format!("name it in params: params '{name}'")));
                    }
                    Some(p) if p.optional => {
                        return Err(Error::invalid_parameter(format!(
                            "{u}: {{{name}}} is in the URL's path, so its key column is required"
                        )));
                    }
                    Some(_) => {}
                }
                rest = &rest[i + j + 1..];
            }
        }
        let header = match o.get("header_name").map(str::trim) {
            None | Some("") => None,
            Some(h) if h.bytes().all(token_byte) => Some(h.to_string()),
            Some(h) => {
                return Err(Error::invalid_parameter(format!(
                    "option header_name must be a header's name, not \"{h}\""
                )));
            }
        };
        let not_found_empty = match text_option(o, "not_found", "error")
            .to_ascii_lowercase()
            .as_str()
        {
            "error" => false,
            "empty" => true,
            other => {
                return Err(Error::invalid_parameter(format!(
                    "not_found must be error or empty, not \"{other}\""
                )));
            }
        };
        let post = match text_option(o, "method", "GET")
            .to_ascii_uppercase()
            .as_str()
        {
            "GET" => false,
            "POST" => true,
            other => {
                return Err(Error::invalid_parameter(format!(
                    "method must be GET or POST, not \"{other}\""
                )));
            }
        };
        let body = o.get("body").map(str::to_string);
        if body.is_some() && !post {
            return Err(Error::invalid_parameter(
                "a body is sent with method 'POST'",
            ));
        }
        if let Some(b) = &body {
            let names = paging_names(&paging);
            for name in placeholders(b) {
                if !params.iter().any(|p| p.name == name) && !names.contains(&name) {
                    return Err(Error::invalid_parameter(format!(
                        "body: {{{name}}} is no key column's nor a page's parameter"
                    ))
                    .with_hint(format!("name it in params: params '{name}'")));
                }
            }
        }
        Ok(Api {
            post,
            body,
            content_type: text_option(o, "content_type", "application/json"),
            retries: o.number("retries", 0..=10)?.unwrap_or(RETRIES),
            max_wait: Duration::from_millis(
                o.number("retry_max_wait_ms", 0..=600_000)?
                    .unwrap_or(MAX_WAIT_MS),
            ),
            cache_ttl: o
                .number("cache_ttl_ms", 0..=86_400_000)?
                .filter(|&t| t > 0)
                .map(Duration::from_millis),
            url,
            path: o
                .get("path")
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            paging,
            max_pages: o.number("max_pages", 1..=1_000_000)?.unwrap_or(MAX_PAGES),
            params,
            list_separator: o
                .get("list_separator")
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            header,
            not_found_empty,
            declared: o.get("columns").map(declared).transpose()?,
        })
    }

    fn url(&self) -> Result<&str> {
        self.url.as_deref().ok_or_else(|| {
            Error::invalid_parameter("an http_json read needs a URL: OPTIONS (url '…')")
        })
    }

    /// The first page's URL of `base` (a binding's).
    fn first(&self, base: &str) -> Next {
        match &self.paging {
            Paging::Offset { .. } => Next::Offset(0),
            Paging::Page { start, .. } => Next::Page(*start),
            _ => Next::Url(base.to_string()),
        }
    }

    /// The URL `next` fetches, from `base` (a page's parameter in the
    /// body, when the body names it, instead).
    fn page_url(&self, base: &str, next: &Next) -> Option<String> {
        let in_body = |name: &str| {
            self.body
                .as_deref()
                .is_some_and(|b| b.contains(&format!("{{{name}}}")))
        };
        let with_query = |url: &str, pairs: &[(&String, &str)]| {
            let kept: Vec<(&String, &str)> =
                pairs.iter().copied().filter(|(k, _)| !in_body(k)).collect();
            with_query(url, &kept)
        };
        Some(match (next, &self.paging) {
            (Next::Done, _) => return None,
            (Next::Url(u), _) => u.clone(),
            (Next::Token(t), Paging::Cursor { param, .. }) => with_query(base, &[(param, t)]),
            (
                Next::Offset(k),
                Paging::Offset {
                    offset_param,
                    limit_param,
                    size,
                },
            ) => with_query(
                base,
                &[
                    (offset_param, &k.to_string()),
                    (limit_param, &size.to_string()),
                ],
            ),
            (Next::Page(n), Paging::Page { param, size, .. }) => match size {
                Some((lp, s)) => with_query(base, &[(param, &n.to_string()), (lp, &s.to_string())]),
                None => with_query(base, &[(param, &n.to_string())]),
            },
            _ => return None,
        })
    }

    /// The body `next` sends: `body` (a binding's) with the page's
    /// parameters put in (`null` where there is none yet).
    fn page_body(&self, body: &str, next: &Next) -> String {
        let mut vals: Vec<(String, String)> = paging_names(&self.paging)
            .into_iter()
            .map(|n| (n, "null".to_string()))
            .collect();
        let mut set = |name: &str, v: String| {
            if let Some(x) = vals.iter_mut().find(|(n, _)| n == name) {
                x.1 = v;
            }
        };
        match (next, &self.paging) {
            (Next::Token(t), Paging::Cursor { param, .. }) => {
                let mut q = String::new();
                crate::parquet::assemble::json_string(t, &mut q);
                set(param, q);
            }
            (
                Next::Offset(k),
                Paging::Offset {
                    offset_param,
                    limit_param,
                    size,
                },
            ) => {
                set(offset_param, k.to_string());
                set(limit_param, size.to_string());
            }
            (Next::Page(n), Paging::Page { param, size, .. }) => {
                set(param, n.to_string());
                if let Some((lp, s)) = size {
                    set(lp, s.to_string());
                }
            }
            _ => {}
        }
        fill(body, &vals)
    }

    /// What comes after a page of `n` items.
    fn after(&self, next: &Next, n: usize, page: &Answer) -> Result<Next> {
        Ok(match (&self.paging, next) {
            (Paging::None, _) => Next::Done,
            (Paging::Link, _) => match link_next(
                page.headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("link"))
                    .map(|(_, v)| v.as_str()),
            ) {
                Some(t) => Next::Url(resolve(&page.url, &t)?),
                None => Next::Done,
            },
            (Paging::Cursor { next_path, .. }, _) => match walk(&page.doc, next_path) {
                None | Some(Json::Null) | Some(Json::Bool(false)) => Next::Done,
                Some(Json::Str(s)) if s.is_empty() => Next::Done,
                Some(Json::Str(s)) if is_http(s) || s.starts_with(['/', '?']) => {
                    Next::Url(resolve(&page.url, s)?)
                }
                Some(Json::Str(s)) => Next::Token(s.clone()),
                Some(Json::Number(n)) => Next::Token(n.clone()),
                Some(other) => {
                    return Err(Error::invalid_text(format!(
                        "{}: the cursor at {next_path} is {}, not a text or a number",
                        page.url,
                        other.text()
                    )));
                }
            },
            (Paging::Offset { size, .. }, Next::Offset(k)) => {
                if (n as u64) < *size {
                    Next::Done
                } else {
                    Next::Offset(k + n as u64)
                }
            }
            (Paging::Page { size, .. }, Next::Page(p)) => {
                if n == 0 || size.as_ref().is_some_and(|(_, s)| (n as u64) < *s) {
                    Next::Done
                } else {
                    Next::Page(p + 1)
                }
            }
            _ => Next::Done,
        })
    }
}

/// Whether `b` may be in a header's name (RFC 9110's `token`).
fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// The names of a pagination's parameters.
fn paging_names(p: &Paging) -> Vec<String> {
    match p {
        Paging::Cursor { param, .. } => vec![param.clone()],
        Paging::Offset {
            offset_param,
            limit_param,
            ..
        } => vec![offset_param.clone(), limit_param.clone()],
        Paging::Page { param, size, .. } => {
            let mut v = vec![param.clone()];
            if let Some((lp, _)) = size {
                v.push(lp.clone());
            }
            v
        }
        Paging::None | Paging::Link => Vec::new(),
    }
}

/// The `{name}`s of a template (a name: letters, digits, `_`, not
/// starting with a digit — a JSON object's `{"…` is none).
fn placeholders(t: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        rest = &rest[i + 1..];
        let Some(j) = rest.find('}') else { break };
        let name = &rest[..j];
        if !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            out.push(name.to_string());
        }
    }
    out
}

/// `t` with each `{name}` of `vals` replaced by its text.
fn fill(t: &str, vals: &[(String, String)]) -> String {
    let mut out = t.to_string();
    for (n, v) in vals {
        out = out.replace(&format!("{{{n}}}"), v);
    }
    out
}

/// A key's value as JSON in a body (a joined list a string).
fn json_text(text: &str, v: Option<&Value>) -> String {
    let mut out = String::new();
    match v {
        Some(v) => crate::parquet::assemble::json_value(v, &mut out),
        None => crate::parquet::assemble::json_string(text, &mut out),
    }
    out
}

/// `params 'owner, repo, state?, user_id=userId'`.
pub(super) fn params(s: &str) -> Result<Vec<Param>> {
    let mut out: Vec<Param> = Vec::new();
    for entry in s.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (col, name) = match entry.split_once('=') {
            Some((c, n)) => (c.trim(), Some(n.trim())),
            None => (entry, None),
        };
        let mut optional = false;
        let col = match col.strip_suffix('?') {
            Some(c) => {
                optional = true;
                c.trim()
            }
            None => col,
        };
        let name = name.map(|n| match n.strip_suffix('?') {
            Some(n) => {
                optional = true;
                n.trim()
            }
            None => n,
        });
        let bad = |s: &str| s.is_empty() || s.contains(['?', '{', '}', '=']);
        if bad(col) || name.is_some_and(bad) {
            return Err(Error::invalid_parameter(format!(
                "option params: \"{entry}\" is not a key column"
            ))
            .with_hint("params 'column, optional_column?, column=parameter_name'"));
        }
        if out.iter().any(|p| p.column == col) {
            return Err(Error::invalid_parameter(format!(
                "option params names {col} twice"
            )));
        }
        out.push(Param {
            column: col.to_string(),
            name: name.unwrap_or(col).to_string(),
            optional,
        });
    }
    Ok(out)
}

/// `columns 'id bigint, name text, at timestamp with time zone'`.
pub(super) fn declared(s: &str) -> Result<Vec<SourceColumn>> {
    let mut out: Vec<SourceColumn> = Vec::new();
    for entry in s.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (name, ty) = match entry.strip_prefix('"') {
            Some(rest) => match rest.split_once('"') {
                Some((n, t)) => (n.to_string(), t.trim()),
                None => (String::new(), ""),
            },
            None => match entry.split_once(char::is_whitespace) {
                Some((n, t)) => (n.to_ascii_lowercase(), t.trim()),
                None => (String::new(), ""),
            },
        };
        let words: Vec<String> = ty.split_whitespace().map(str::to_ascii_lowercase).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let Some(ty) = (!name.is_empty())
            .then(|| DataType::parse(&words))
            .flatten()
        else {
            return Err(Error::invalid_parameter(format!(
                "option columns: \"{entry}\" is not a column's name and type"
            ))
            .with_hint("columns 'id bigint, name text, created timestamptz'"));
        };
        if out.iter().any(|c| c.name == name) {
            return Err(Error::duplicate_column(format!(
                "column \"{name}\" specified more than once"
            )));
        }
        out.push(SourceColumn {
            name,
            ty,
            nullable: true,
        });
    }
    Ok(out)
}

/// What follows a page.
#[derive(Clone, Debug, PartialEq)]
enum Next {
    Url(String),
    Token(String),
    Offset(u64),
    Page(u64),
    Done,
}

/// `s` percent-encoded but for RFC 3986's unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `url` with `pairs` added to its query.
fn with_query(url: &str, pairs: &[(&String, &str)]) -> String {
    let mut out = url.to_string();
    for (k, v) in pairs {
        out.push(if out.contains('?') { '&' } else { '?' });
        out.push_str(&encode(k));
        out.push('=');
        out.push_str(&encode(v));
    }
    out
}

/// A key's value as a parameter's text.
fn param_text(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        v => v.render(),
    }
}

/// `target` (a `Link`'s, a cursor's) read against the URL of the answer
/// that gave it (RFC 3986 §5.2).
fn resolve(base: &str, target: &str) -> Result<String> {
    nucleus_http::Url::parse(base)
        .and_then(|b| b.join(target))
        .map(|u| u.to_string())
        .map_err(|e| Error::invalid_text(format!("{base}: the next page's URL {target}: {e}")))
}

/// The value at `path` (`meta.next`, keys and indexes by dots).
fn walk<'j>(doc: &'j Json, path: &str) -> Option<&'j Json> {
    let mut at = doc;
    for key in path
        .trim_start_matches("$.")
        .split('.')
        .filter(|k| !k.is_empty())
    {
        at = at.get(key)?;
    }
    Some(at)
}

/// The items of an answer: at `path` (nothing there is an error, `null`
/// no items), else the answer; an array's elements, anything else one.
pub(super) fn items(doc: Json, path: Option<&str>, url: &str) -> Result<Vec<Json>> {
    let at = match path {
        Some(p) => walk(&doc, p).cloned().ok_or_else(|| {
            Error::invalid_parameter(format!("{url}: the answer has nothing at {p}"))
                .with_hint("path names where the items are: path 'data.items'")
        })?,
        None => doc,
    };
    Ok(match at {
        Json::Null => Vec::new(),
        Json::Array(a) => a.into_iter().filter(|v| *v != Json::Null).collect(),
        other => vec![other],
    })
}

/// The target of the link whose relation is `next` in `Link` header
/// values (RFC 8288 §3: `<uri>; rel="next"; …, <uri>; rel=last`).
fn link_next<'h>(values: impl Iterator<Item = &'h str>) -> Option<String> {
    for v in values {
        let b = v.as_bytes();
        let mut i = 0;
        while i < b.len() {
            // A link: `<target>`, then `; name[=value]` parameters to a `,`.
            while i < b.len() && b[i] != b'<' {
                i += 1;
            }
            let Some(len) = v.get(i + 1..).and_then(|r| r.find('>')) else {
                break;
            };
            let target = &v[i + 1..i + 1 + len];
            i += len + 2;
            let mut next = false;
            loop {
                while i < b.len() && matches!(b[i], b' ' | b'\t') {
                    i += 1;
                }
                if i >= b.len() || b[i] == b',' {
                    i += 1;
                    break;
                }
                if b[i] != b';' {
                    // Not a parameter: on to the next link.
                    while i < b.len() && b[i] != b',' {
                        i += 1;
                    }
                    continue;
                }
                i += 1;
                while i < b.len() && matches!(b[i], b' ' | b'\t') {
                    i += 1;
                }
                let start = i;
                while i < b.len() && !matches!(b[i], b'=' | b';' | b',' | b' ' | b'\t') {
                    i += 1;
                }
                let name = &v[start..i];
                while i < b.len() && matches!(b[i], b' ' | b'\t') {
                    i += 1;
                }
                let mut value = Vec::new();
                if i < b.len() && b[i] == b'=' {
                    i += 1;
                    while i < b.len() && matches!(b[i], b' ' | b'\t') {
                        i += 1;
                    }
                    if i < b.len() && b[i] == b'"' {
                        i += 1;
                        while i < b.len() && b[i] != b'"' {
                            if b[i] == b'\\' && i + 1 < b.len() {
                                i += 1;
                            }
                            value.push(b[i]);
                            i += 1;
                        }
                        i += 1;
                    } else {
                        while i < b.len() && !matches!(b[i], b';' | b',') {
                            value.push(b[i]);
                            i += 1;
                        }
                    }
                }
                if name.eq_ignore_ascii_case("rel")
                    && String::from_utf8_lossy(&value)
                        .split_ascii_whitespace()
                        .any(|r| r.eq_ignore_ascii_case("next"))
                {
                    next = true;
                }
            }
            if next {
                return Some(target.trim().to_string());
            }
        }
    }
    None
}

/// An answer: the URL it came from (the last redirect's), its headers,
/// its JSON.
#[derive(Clone)]
struct Answer {
    url: String,
    headers: Vec<(String, String)>,
    doc: Json,
}

/// A kept answer.
struct Kept {
    key: [u8; 32],
    until: Instant,
    size: usize,
    answer: Arc<Answer>,
}

fn kept() -> &'static Mutex<VecDeque<Kept>> {
    static K: OnceLock<Mutex<VecDeque<Kept>>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// How long `Retry-After` says to wait: seconds, or an HTTP date (RFC
/// 9110 §10.2.3; IMF-fixdate).
fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    let v = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))?
        .1
        .trim()
        .to_string();
    if let Ok(s) = v.parse::<u64>() {
        return Some(Duration::from_secs(s));
    }
    let at = http_date(&v)?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(Duration::from_secs(at.saturating_sub(now)))
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` as seconds since 1970.
fn http_date(v: &str) -> Option<u64> {
    let p: Vec<&str> = v.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = p.as_slice() else {
        return None;
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m = months.iter().position(|x| x == month)? as i64 + 1;
    let (d, y): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let t: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let [h, mi, sec] = t.as_slice() else {
        return None;
    };
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

/// Asks `url` of the API at `home` (its `body` when a POST): `None` for a
/// `404` read as no rows.  Asked again on the answers that say to, from
/// the cache when kept.
fn fetch(
    access: &Access,
    api: &Api,
    home: &str,
    url: &str,
    body: Option<&str>,
    deadline: Option<Instant>,
) -> Result<Option<Answer>> {
    access.policy.check(&Location::Url(url.to_string()))?;
    let key = api.cache_ttl.map(|_| {
        let mut k = String::new();
        for part in [
            if api.post { "POST" } else { "GET" },
            url,
            body.unwrap_or(""),
            access.secret.as_deref().unwrap_or(""),
            api.header.as_deref().unwrap_or(""),
        ] {
            k.push_str(&part.len().to_string());
            k.push(':');
            k.push_str(part);
        }
        nucleus_sql::ext::sha256(k.as_bytes())
    });
    if let Some(key) = &key {
        let mut g = kept().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        g.retain(|k| k.until > now);
        if let Some(k) = g.iter().find(|k| k.key == *key) {
            return Ok(Some((*k.answer).clone()));
        }
    }
    let mut attempt = 0u64;
    loop {
        match ask(access, api, home, url, body, deadline)? {
            Asked::Done(answer) => {
                if let (Some(key), Some(ttl), Some(a)) = (key, api.cache_ttl, &answer) {
                    let size = a.size;
                    let mut g = kept().lock().unwrap_or_else(|e| e.into_inner());
                    g.retain(|k| k.key != key);
                    g.push_back(Kept {
                        key,
                        until: Instant::now() + ttl,
                        size,
                        answer: Arc::new(a.answer.clone()),
                    });
                    let mut total: usize = g.iter().map(|k| k.size).sum();
                    while g.len() > CACHE_ENTRIES || total > CACHE_BYTES {
                        let Some(old) = g.pop_front() else { break };
                        total -= old.size;
                    }
                }
                return Ok(answer.map(|a| a.answer));
            }
            Asked::Again(e, wait) => {
                if attempt >= api.retries {
                    return Err(e.with_hint(format!(
                        "asked {} times; retries => 'n' asks more often",
                        attempt + 1
                    )));
                }
                let wait = wait.unwrap_or(Duration::from_millis(500 << attempt.min(16)));
                if wait > api.max_wait {
                    return Err(e.with_hint(format!(
                        "the API asks to wait {} s, more than retry_max_wait_ms",
                        wait.as_secs()
                    )));
                }
                if let Some(d) = deadline
                    && Instant::now() + wait >= d
                {
                    return Err(e.with_hint(
                        "the API asks to wait past the statement's time: asked once more it could answer",
                    ));
                }
                std::thread::sleep(wait);
                attempt += 1;
            }
        }
    }
}

/// An answer with its size (for the cache).
struct Sized {
    answer: Answer,
    size: usize,
}

/// One request's outcome: an answer (`None`: a 404 read as no rows), or
/// an error to ask again after (the wait the answer asked for).
enum Asked {
    Done(Option<Sized>),
    Again(Error, Option<Duration>),
}

/// One request.
fn ask(
    access: &Access,
    api: &Api,
    home: &str,
    url: &str,
    body: Option<&str>,
    deadline: Option<Instant>,
) -> Result<Asked> {
    let target = nucleus_http::Url::parse(url).map_err(|e| io(url, e))?;
    let origin =
        nucleus_http::Url::parse(&home.replace(['{', '}'], "")).map_err(|e| io(home, e))?;
    if access.secret.is_some() && !origin.same_origin(&target) {
        return Err(Error::insufficient_privilege(format!(
            "{url} is not at the API's origin ({home}): its secret is not sent there"
        )));
    }
    let mut timeout = access.timeout;
    let mut total = timeout * 4;
    if let Some(d) = deadline {
        let left = d.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::query_canceled(
                "canceling statement due to statement timeout",
            ));
        }
        timeout = timeout.min(left);
        total = total.min(left);
    }
    let credential = match (&access.secret, &api.header) {
        (Some(s), Some(h)) => Some((h.as_str(), s.clone())),
        (Some(s), None) => Some(("Authorization", format!("Bearer {s}"))),
        (None, _) => None,
    };
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json")];
    if let Some((h, v)) = &credential {
        headers.push((h, v.as_str()));
    }
    if api.post {
        headers.push(("Content-Type", api.content_type.as_str()));
    }
    // A redirect: checked against the lists; to another origin only
    // without a secret in a header of the API's own (nucleus-http drops
    // `Authorization` there itself).
    let policy = access.policy.clone();
    let keep_origin = access.secret.is_some() && api.header.is_some();
    let approve = move |u: &nucleus_http::Url| -> std::result::Result<(), String> {
        if keep_origin && !origin.same_origin(u) {
            return Err(format!(
                "a redirect to {u}, another origin, would carry the API's secret"
            ));
        }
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
        method: if api.post { "POST" } else { "GET" },
        url,
        headers: &headers,
        body: body.map(str::as_bytes).or(api.post.then_some(&b""[..])),
        timeout,
        total: Some(total),
        limit: PAGE_LIMIT,
        ..Default::default()
    };
    let stream = match nucleus_http::open(&request, &options) {
        Ok(s) => s,
        // A connection that failed: a GET asked again.
        Err(e) if !api.post => return Ok(Asked::Again(io(url, e), None)),
        Err(e) => return Err(io(url, e)),
    };
    let meta = stream.meta.clone();
    let body = stream.bytes().map_err(|e| io(url, e))?;
    if meta.status == 404 && api.not_found_empty {
        return Ok(Asked::Done(None));
    }
    if matches!(meta.status, 429 | 502 | 503 | 504) {
        let wait = retry_after(&meta.headers);
        return Ok(Asked::Again(
            Error::io(format!("{url}: HTTP {}", meta.status)),
            wait,
        ));
    }
    if !(200..300).contains(&meta.status) {
        let answer = nucleus_http::Response {
            status: meta.status,
            headers: Vec::new(),
            body,
        };
        let excerpt = answer.body_text(200);
        let e = Error::io(format!(
            "{url}: HTTP {}{}{excerpt}",
            meta.status,
            if excerpt.is_empty() { "" } else { ": " }
        ));
        return Err(match meta.status {
            401 | 403 => e.with_hint(
                "the API refused the request: check the secret (the server's or the user mapping's) and header_name",
            ),
            404 => e.with_hint("not_found 'empty' reads a missing resource as no rows"),
            429 => e.with_hint("the API limits its rate: read fewer pages (a LIMIT, a narrower filter)"),
            _ => e,
        });
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| Error::untranslatable(format!("{url}: the answer is not UTF-8")))?;
    let doc = Json::parse(text.trim_start_matches('\u{feff}'))
        .map_err(|e| Error::invalid_text(format!("{url}: the answer is not JSON: {e}")))?;
    Ok(Asked::Done(Some(Sized {
        size: body.len(),
        answer: Answer {
            url: meta.url,
            headers: meta.headers,
            doc,
        },
    })))
}

/// The JSON `url` answers — a GET, or with `form` a POST of it
/// (`application/x-www-form-urlencoded`) — `token` sent as a bearer
/// token to the URL's origin only (an Iceberg REST catalog's calls).
pub(super) fn get_json(
    access: &Access,
    url: &str,
    token: Option<&str>,
    form: Option<&[u8]>,
) -> Result<Json> {
    access.policy.check(&Location::Url(url.to_string()))?;
    let origin = nucleus_http::Url::parse(url).map_err(|e| io(url, e))?;
    let bearer = token.map(|t| format!("Bearer {t}"));
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json")];
    if let Some(b) = &bearer {
        headers.push(("Authorization", b.as_str()));
    }
    if form.is_some() {
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
    }
    let policy = access.policy.clone();
    let keep_origin = token.is_some() || form.is_some();
    let approve = move |u: &nucleus_http::Url| -> std::result::Result<(), String> {
        if keep_origin && !origin.same_origin(u) {
            return Err(format!(
                "a redirect to {u}, another origin, would carry a credential"
            ));
        }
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
        method: if form.is_some() { "POST" } else { "GET" },
        url,
        headers: &headers,
        body: form,
        timeout: access.timeout,
        total: Some(access.timeout * 4),
        limit: PAGE_LIMIT,
        ..Default::default()
    };
    let stream = nucleus_http::open(&request, &options).map_err(|e| io(url, e))?;
    let status = stream.meta.status;
    let body = stream.bytes().map_err(|e| io(url, e))?;
    if !(200..300).contains(&status) {
        let answer = nucleus_http::Response {
            status,
            headers: Vec::new(),
            body,
        };
        let excerpt = answer.body_text(200);
        let e = Error::io(format!(
            "{url}: HTTP {status}{}{excerpt}",
            if excerpt.is_empty() { "" } else { ": " }
        ));
        return Err(match status {
            401 | 403 => e.with_hint("the catalog refused the request: check the secret"),
            404 => Error::undefined_object(e.message),
            _ => e,
        });
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| Error::untranslatable(format!("{url}: the answer is not UTF-8")))?;
    Json::parse(text.trim_start_matches('\u{feff}'))
        .map_err(|e| Error::invalid_text(format!("{url}: the answer is not JSON: {e}")))
}

/// One series of pages: a binding of the key columns.
struct Binding {
    base: String,
    /// The body (a POST's), its key columns put in.
    body: Option<String>,
    /// Key columns' values for items without them.
    fill: Vec<(usize, Value)>,
    next: Next,
    pages: u64,
}

/// A key parameter's value in a binding: its text, and the value an item
/// without the column gets (none for a joined list).
type Bound = (usize, String, Option<Value>);

/// The URL of a binding: `{name}` replaced in the template, the rest in
/// the query — but those the body names.
fn bound_url(template: &str, params: &[Param], binding: &[Bound], body: Option<&str>) -> String {
    let mut url = template.to_string();
    let mut query: Vec<(&String, &str)> = Vec::new();
    for (p, text, _) in binding {
        let name = &params[*p].name;
        let slot = format!("{{{name}}}");
        if body.is_some_and(|b| b.contains(&slot)) {
            continue;
        }
        if url.contains(&slot) {
            // `.` and `..` would be another path.
            let seg = if !text.is_empty() && text.bytes().all(|b| b == b'.') {
                "%2E".repeat(text.len())
            } else {
                encode(text)
            };
            url = url.replace(&slot, &seg);
        } else {
            query.push((name, text));
        }
    }
    with_query(&url, &query)
}

/// The body of a binding: each key column's `{name}` its JSON (`null`
/// when not bound).
fn bound_body(template: &str, params: &[Param], binding: &[Bound]) -> String {
    let vals: Vec<(String, String)> = params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let v = binding
                .iter()
                .find(|(b, _, _)| *b == i)
                .map_or("null".to_string(), |(_, t, v)| json_text(t, v.as_ref()));
            (p.name.clone(), v)
        })
        .collect();
    fill(template, &vals)
}

/// A read's pages, fetched as their rows are asked for.
struct Pager {
    api: Api,
    access: Access,
    home: String,
    bindings: std::vec::IntoIter<Vec<Bound>>,
    keys: Vec<usize>,
    current: Option<Binding>,
    items: VecDeque<Json>,
    cols: Vec<SourceColumn>,
    wanted: Vec<bool>,
    filter: Filtered,
    deadline: Option<Instant>,
    failed: bool,
}

impl Pager {
    /// The next page's items into `self.items`; `false` when there are no
    /// more pages.
    fn page(&mut self) -> Result<bool> {
        loop {
            let mut b = match self.current.take() {
                Some(b) => b,
                None => {
                    let Some(binding) = self.bindings.next() else {
                        return Ok(false);
                    };
                    let template = self.api.url()?;
                    let base = bound_url(
                        template,
                        &self.api.params,
                        &binding,
                        self.api.body.as_deref(),
                    );
                    let body = self
                        .api
                        .body
                        .as_deref()
                        .map(|t| bound_body(t, &self.api.params, &binding));
                    Binding {
                        next: self.api.first(&base),
                        base,
                        body,
                        fill: binding
                            .into_iter()
                            .filter_map(|(p, _, v)| Some((self.keys[p], v?)))
                            .collect(),
                        pages: 0,
                    }
                }
            };
            let Some(url) = self.api.page_url(&b.base, &b.next) else {
                continue;
            };
            if b.pages >= self.api.max_pages {
                return Err(Error::program_limit(format!(
                    "{}: more than {} pages",
                    b.base, self.api.max_pages
                ))
                .with_hint("max_pages reads more; a LIMIT or a narrower filter reads fewer"));
            }
            b.pages += 1;
            let body = b.body.as_deref().map(|t| self.api.page_body(t, &b.next));
            match fetch(
                &self.access,
                &self.api,
                &self.home,
                &url,
                body.as_deref(),
                self.deadline,
            )? {
                None => b.next = Next::Done,
                Some(answer) => {
                    let got = items(answer.doc.clone(), self.api.path.as_deref(), &answer.url)?;
                    b.next = self.api.after(&b.next, got.len(), &answer)?;
                    self.items.extend(got);
                    // Fill from this binding.
                    self.current = Some(b);
                    return Ok(true);
                }
            }
            self.current = Some(b);
        }
    }

    fn row(&self, item: &Json) -> Result<Row> {
        let mut row = json_row(item, &self.cols, &self.wanted)?;
        if let (Json::Object(_), Some(b)) = (item, &self.current) {
            for (c, v) in &b.fill {
                if item.get(&self.cols[*c].name).is_none() {
                    row[*c] = v.clone();
                }
            }
        }
        Ok(row)
    }
}

impl Iterator for Pager {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if self.failed || self.filter.done() {
                return None;
            }
            if let Some(item) = self.items.pop_front() {
                match self.row(&item) {
                    Ok(row) if self.filter.keep(&row) => return Some(Ok(row)),
                    Ok(_) => continue,
                    Err(e) => {
                        self.failed = true;
                        return Some(Err(e));
                    }
                }
            }
            match self.page() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// The values a key column is bound to by the sent conjuncts: those of
/// its `=` and `IN`s (all of them), `None` when it has none.
pub(super) fn bound_values(column: usize, conjuncts: &[Conjunct]) -> Option<Vec<Value>> {
    let same = |a: &Value, b: &Value| a.sql_eq(b).ok().flatten() == Some(true);
    let mut set: Option<Vec<Value>> = None;
    for c in conjuncts.iter().filter(|c| c.column() == column) {
        let vals: Vec<Value> = match c {
            Conjunct::Compare {
                op: Op::Eq, value, ..
            } => vec![value.clone()],
            Conjunct::In { values, .. } => values.clone(),
            _ => continue,
        };
        set = Some(match set {
            None => {
                let mut out: Vec<Value> = Vec::new();
                for v in vals {
                    if !out.iter().any(|o| same(o, &v)) {
                        out.push(v);
                    }
                }
                out
            }
            Some(prev) => prev
                .into_iter()
                .filter(|p| vals.iter().any(|v| same(p, v)))
                .collect(),
        });
    }
    set
}

/// `http_json`: an HTTP JSON API's items as rows (PLAN.md §M24 X10).
pub struct HttpJson;

impl Connector for HttpJson {
    fn name(&self) -> &str {
        "http_json"
    }

    fn check(&self, o: &Options) -> Result<()> {
        Api::of(o).map(|_| ())
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        match Api::of(o) {
            Ok(Api { url: Some(u), .. }) => vec![Location::Url(u)],
            _ => match o.get("base_url") {
                Some(b) if is_http(b.trim()) => vec![Location::Url(b.trim().to_string())],
                _ => Vec::new(),
            },
        }
    }

    fn bid(&self, _: &Options, _: &[SourceColumn], _: &Conjunct) -> Support {
        // Key columns' `=` and `IN` are asked of the API; every conjunct
        // is checked on the rows here as well.
        Support::Exact
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let api = Api::of(o)?;
        if let Some(d) = api.declared.clone() {
            return Ok(d);
        }
        let url = api.url()?.to_string();
        let required: Vec<&str> = api
            .params
            .iter()
            .filter(|p| !p.optional)
            .map(|p| p.column.as_str())
            .collect();
        if !required.is_empty() {
            return Err(Error::invalid_column_reference(format!(
                "the columns of {url} cannot be sampled: its key columns {} need values",
                required.join(", ")
            ))
            .with_hint(
                "declare them: CREATE FOREIGN TABLE t (name type, …) SERVER s OPTIONS (…), or read_http_json(…, columns => 'name type, …')",
            ));
        }
        let access = Access::new(cx, o);
        let deadline = cx.time_left().map(|t| Instant::now() + t);
        let first = api.page_url(&url, &api.first(&url)).unwrap_or(url.clone());
        let body = api
            .body
            .as_deref()
            .map(|t| api.page_body(&bound_body(t, &api.params, &[]), &api.first(&url)));
        let sample = match fetch(&access, &api, &url, &first, body.as_deref(), deadline)? {
            Some(a) => {
                let mut got = items(a.doc, api.path.as_deref(), &a.url)?;
                got.truncate(SAMPLE_ROWS);
                got
            }
            None => Vec::new(),
        };
        let mut cols = json_columns(&sample);
        for p in &api.params {
            if !cols.iter().any(|c| c.name == p.column) {
                cols.push(SourceColumn {
                    name: p.column.clone(),
                    ty: DataType::Text,
                    nullable: true,
                });
            }
        }
        if cols.is_empty() {
            return Err(Error::invalid_parameter(format!(
                "{url} has no items to take columns from"
            ))
            .with_hint("declare them: columns => 'name type, …', or path => where the items are"));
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
        let api = Api::of(o)?;
        let home = api.url()?.to_string();
        // The key columns, and the values the conditions bind them to.
        let mut keys = Vec::with_capacity(api.params.len());
        let mut sets: Vec<(usize, Vec<Value>)> = Vec::new();
        let mut missing: Vec<&str> = Vec::new();
        for (i, p) in api.params.iter().enumerate() {
            let c = cols
                .iter()
                .position(|c| c.name == p.column)
                .or_else(|| {
                    cols.iter()
                        .position(|c| c.name.eq_ignore_ascii_case(&p.column))
                })
                .ok_or_else(|| {
                    Error::undefined_column(format!(
                        "key column \"{}\" (option params) is not a column of {home}",
                        p.column
                    ))
                })?;
            keys.push(c);
            match bound_values(c, &req.conjuncts) {
                Some(vals) => sets.push((i, vals)),
                None if p.optional => {}
                None => missing.push(&p.column),
            }
        }
        if !missing.is_empty() {
            let example = missing
                .iter()
                .map(|m| format!("{m} = …"))
                .collect::<Vec<_>>()
                .join(" AND ");
            return Err(Error::invalid_column_reference(format!(
                "{home} needs a value for its key column{} {}",
                if missing.len() > 1 { "s" } else { "" },
                missing.join(", ")
            ))
            .with_hint(format!(
                "bind each with = or IN in the WHERE clause: WHERE {example}"
            )));
        }
        // One binding for each combination of the values (an IN joined
        // into one parameter by list_separator).
        let mut bindings: Vec<Vec<Bound>> = vec![Vec::new()];
        for (p, vals) in sets {
            let choices: Vec<(String, Option<Value>)> = match &api.list_separator {
                Some(sep) if vals.len() > 1 => vec![(
                    vals.iter().map(param_text).collect::<Vec<_>>().join(sep),
                    None,
                )],
                _ => vals
                    .into_iter()
                    .map(|v| (param_text(&v), Some(v)))
                    .collect(),
            };
            if bindings.len() * choices.len() > MAX_BINDINGS {
                return Err(Error::program_limit(format!(
                    "{home}: the key columns' values make more than {MAX_BINDINGS} requests"
                ))
                .with_hint("list_separator ',' sends an IN list as one parameter"));
            }
            bindings = bindings
                .into_iter()
                .flat_map(|b| {
                    choices.iter().map(move |(t, v)| {
                        let mut b = b.clone();
                        b.push((p, t.clone(), v.clone()));
                        b
                    })
                })
                .collect();
        }
        let wanted: Vec<bool> = (0..cols.len())
            .map(|i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        Ok(Box::new(Pager {
            access: Access::new(cx, o),
            deadline: cx.time_left().map(|t| Instant::now() + t),
            api,
            home,
            bindings: bindings.into_iter(),
            keys,
            current: None,
            items: VecDeque::new(),
            cols: cols.to_vec(),
            wanted,
            filter: Filtered::new(req),
            failed: false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_headers_follow_rfc_8288() {
        let next = |v: &str| link_next(std::iter::once(v));
        assert_eq!(
            next(
                r#"<https://a.example/x?page=2>; rel="next", <https://a.example/x?page=9>; rel="last""#
            ),
            Some("https://a.example/x?page=2".into())
        );
        assert_eq!(
            next(
                r#"<https://a.example/x?page=1>; rel="prev first", </x?a=1,2>; title="a, b"; REL=Next"#
            ),
            Some("/x?a=1,2".into())
        );
        assert_eq!(next(r#"<https://a.example/x>; rel="nextish""#), None);
        assert_eq!(next(r#"<https://a.example/x>; rel=last"#), None);
        assert_eq!(next("garbage"), None);
        assert_eq!(
            link_next(["<a>; rel=prev", "<b>; rel=next"].into_iter()),
            Some("b".into())
        );
    }

    #[test]
    fn params_and_columns_parse() {
        let p = params("owner, repo , state?, user_id=userId, q?=search").unwrap();
        assert_eq!(
            p.iter()
                .map(|p| (p.column.as_str(), p.name.as_str(), p.optional))
                .collect::<Vec<_>>(),
            [
                ("owner", "owner", false),
                ("repo", "repo", false),
                ("state", "state", true),
                ("user_id", "userId", false),
                ("q", "search", true),
            ]
        );
        assert!(params("a, a").is_err());
        assert!(params("a=").is_err());
        let c = declared("id bigint, \"userId\" text, at timestamp with time zone").unwrap();
        assert_eq!(c[0].ty, DataType::BigInt);
        assert_eq!(c[1].name, "userId");
        assert_eq!(c[2].ty, DataType::TimestampTz);
        assert!(declared("id nosuchtype").is_err());
        assert!(declared("id").is_err());
    }

    #[test]
    fn urls_are_bound_and_encoded() {
        let p = params("owner, q?=search").unwrap();
        assert_eq!(
            bound_url(
                "https://a.example/repos/{owner}/issues?per_page=5",
                &p,
                &[(0, "a b/c".into(), None), (1, "x&y=z".into(), None)],
                None
            ),
            "https://a.example/repos/a%20b%2Fc/issues?per_page=5&search=x%26y%3Dz"
        );
        assert_eq!(
            bound_url(
                "https://a.example/{owner}",
                &p,
                &[(0, "..".into(), None)],
                None
            ),
            "https://a.example/%2E%2E"
        );
    }
}
