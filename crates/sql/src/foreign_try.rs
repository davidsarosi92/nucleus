// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Links tried from the server that uses them (PLAN.md §M30 A12):
//! `nc_try_server('hq')`, a foreign server with the mapping of the role
//! that asks, and `nc_try_address('host:port')`, any address, for an
//! administrator alone — a role could else search the server's network.

use std::sync::Arc;
use std::time::Duration;

use nucleus_kv::KvTxn;

use crate::error::{Error, Result};
use crate::ext::{Arg, ArgInfo, CallContext, TableFunction, TableSignature};
use crate::foreign::{self, Options};
use crate::types::{DataType, Row, Value};

/// What became of a connection tried ([`foreign::Connector::attempt`]).
#[derive(Debug, Default)]
pub struct Attempt {
    /// How long it took, to the login's end or the failure.
    pub took: Duration,
    /// The other's release, where it says it.
    pub release: Option<String>,
    /// Whether the connection was encrypted (an address asked: whether it
    /// speaks TLS); `None`: not known.
    pub tls: Option<bool>,
    /// Where it failed — `name`, `network`, `tls`, `protocol`, `login`, or
    /// `refused` before anything was sent — and why.
    pub failed: Option<(&'static str, Error)>,
}

impl Attempt {
    /// One refused here, nothing sent.
    pub fn refused(e: Error) -> Attempt {
        Attempt {
            failed: Some(("refused", e)),
            ..Attempt::default()
        }
    }
}

/// The two functions.
#[derive(Clone, Copy)]
enum Try {
    Server,
    Address,
}

/// Registers them.
pub(crate) fn register(r: &mut crate::ext::Registry) -> Result<()> {
    r.add_table_function(Arc::new(Try::Server))?;
    r.add_table_function(Arc::new(Try::Address))
}

/// Errors that are the statement's, not the link's: a cancelled one, a
/// routine that may not reach so far, a server or a privilege missing.
fn of_the_statement(e: &Error) -> bool {
    matches!(e.code, "57014" | "2F004")
}

fn row(address: Option<String>, tried: Option<Attempt>) -> Row {
    let text = |s: Option<String>| s.map_or(Value::Null, Value::Text);
    let Some(a) = tried else {
        let mut row = vec![text(address)];
        row.resize(9, Value::Null);
        return row;
    };
    let ms = (a.took.as_secs_f64() * 1e6).round() / 1e3;
    let sent = !matches!(a.failed, Some(("refused", _)));
    let (at, e) = a.failed.unzip();
    vec![
        text(address),
        Value::Bool(at.is_none()),
        text(at.map(str::to_string)),
        text(e.as_ref().map(|e| e.code.to_string())),
        text(e.as_ref().map(|e| e.message.clone())),
        text(e.and_then(|e| e.hint)),
        if sent { Value::Float(ms) } else { Value::Null },
        text(a.release),
        a.tls.map_or(Value::Null, Value::Bool),
    ]
}

/// `host`, `host:port`, `[::1]:port` as a connector's options.
fn address(s: &str) -> Result<Options> {
    let wrong = || Error::invalid_parameter(format!("\"{s}\" is not host or host:port"));
    let (host, port) = match s.strip_prefix('[') {
        Some(rest) => {
            let (h, rest) = rest.split_once(']').ok_or_else(wrong)?;
            match rest {
                "" => (h, None),
                _ => (h, Some(rest.strip_prefix(':').ok_or_else(wrong)?)),
            }
        }
        // (An IPv6 address without brackets has no port.)
        None if s.matches(':').count() > 1 => (s, None),
        None => match s.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        },
    };
    if host.is_empty()
        || host.contains(|c: char| c.is_whitespace() || c.is_control() || "/@".contains(c))
    {
        return Err(wrong());
    }
    let mut out = vec![("host".to_string(), host.to_string())];
    if let Some(p) = port {
        if p.parse::<u16>().map_or(true, |p| p == 0) {
            return Err(wrong());
        }
        out.push(("port".into(), p.into()));
    }
    Ok(foreign::merged(&[&out]))
}

fn try_server(cx: &CallContext<'_>, name: &str) -> Result<Row> {
    let txn: &dyn KvTxn = cx.txn();
    let (c, o) = match foreign::as_current(txn, name)? {
        (_, Err(e)) => return Ok(row(None, Some(Attempt::refused(e)))),
        (c, Ok(o)) => (c, o),
    };
    let shown = foreign::shown_address(&*c, &o);
    let tried = foreign::with_context(cx, &*c, &o, &mut |cx| c.attempt(cx, &o));
    match tried {
        Ok(a) => Ok(row(shown, a)),
        Err(e) if of_the_statement(&e) => Err(e),
        Err(e) => Ok(row(shown, Some(Attempt::refused(e)))),
    }
}

fn try_address(cx: &CallContext<'_>, s: &str) -> Result<Row> {
    crate::access::require_superuser("trying an address that is no foreign server's")?;
    let o = address(s)?;
    let c = foreign::connector("nucleus")?;
    let shown = foreign::shown_address(&*c, &o);
    let a = foreign::with_context(cx, &*c, &o, &mut |cx| c.ask(cx, &o))?;
    Ok(row(shown, Some(a)))
}

impl TableFunction for Try {
    fn name(&self) -> &str {
        match self {
            Try::Server => "nc_try_server",
            Try::Address => "nc_try_address",
        }
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        1..=1
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<TableSignature> {
        let t = |n: &str| (n.to_string(), Some(DataType::Text));
        Ok(TableSignature {
            args: vec![Arg::Convert(DataType::Text)],
            columns: vec![
                t("address"),
                ("reached".into(), Some(DataType::Bool)),
                t("failed_at"),
                t("code"),
                t("message"),
                t("hint"),
                ("time_ms".into(), Some(DataType::Float)),
                t("release"),
                ("tls".into(), Some(DataType::Bool)),
            ],
        })
    }

    fn rows(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Vec<Row>> {
        let [Value::Text(what)] = args else {
            return Ok(Vec::new());
        };
        Ok(vec![match self {
            Try::Server => try_server(cx, what)?,
            Try::Address => try_address(cx, what)?,
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_read() {
        let of = |s: &str| {
            address(s)
                .map(|o| {
                    (
                        o.get("host").unwrap().to_string(),
                        o.get("port").map(String::from),
                    )
                })
                .map_err(|e| e.code)
        };
        let is = |h: &str, p: Option<&str>| Ok((h.to_string(), p.map(String::from)));
        assert_eq!(of("db.internal"), is("db.internal", None));
        assert_eq!(of("db.internal:20035"), is("db.internal", Some("20035")));
        assert_eq!(of("[::1]:5"), is("::1", Some("5")));
        assert_eq!(of("[::1]"), is("::1", None));
        assert_eq!(of("fe80::1"), is("fe80::1", None));
        for wrong in [
            "", ":5", "h:", "h:0", "h:70000", "[::1", "[::1]5", "u@h", "h/x", "a b",
        ] {
            assert_eq!(of(wrong), Err("22023"), "{wrong}");
        }
    }
}
