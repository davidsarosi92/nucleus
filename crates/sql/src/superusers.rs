// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Where administrators log in from (PLAN.md §M30 A11): the server's
//! setting `superuser_from` — `local` (this machine: loopback addresses,
//! the Unix socket), networks besides (`local, 10.0.5.0/24`), or `any`.
//!
//! Asked of every login of an administrator once its password is right —
//! whatever the front end, in [`crate::session::Session::admit`] — and of
//! `SET ROLE` to one.  A database claimed by `nucleus init` or an
//! installer has `local`; one from before keeps `any`, its default.  The
//! access rules ([`crate::rules`]) are asked besides: they know roles by
//! name alone.

use std::net::IpAddr;

use nucleus_kv::KvTxn;

use crate::access::Context;
use crate::error::{Error, Result};

/// The setting.
pub const SETTING: &str = "superuser_from";

/// This machine: no address (the Unix socket, an embedded database, a
/// shell on the directory) or a loopback one.
fn is_local(addr: Option<IpAddr>) -> bool {
    addr.is_none_or(|a| a.to_canonical().is_loopback())
}

/// The setting's value checked, as it is kept.
pub(crate) fn check(v: &str) -> Result<String> {
    let v = v.trim();
    if matches!(v, "any" | "local") {
        return Ok(v.to_string());
    }
    let mut out = Vec::new();
    for part in v.split(',').map(str::trim) {
        if part != "local" {
            crate::inet::parse_cidr(part).map_err(|_| {
                Error::invalid_parameter(format!(
                    "\"{part}\": local, any, or networks (local, 10.0.5.0/24)"
                ))
            })?;
        }
        out.push(part);
    }
    // (This machine's own always: the way back in.)
    if !out.contains(&"local") {
        out.insert(0, "local");
    }
    Ok(out.join(", "))
}

/// Whether value `v` lets one in from `addr`.
fn lets_in(v: &str, addr: Option<IpAddr>) -> Result<bool> {
    if v == "any" || is_local(addr) {
        return Ok(true);
    }
    let Some(addr) = addr else {
        return Ok(true);
    };
    let host = crate::rules::host(addr.to_canonical());
    for part in v.split(',').map(str::trim).filter(|p| *p != "local") {
        if host.within(crate::inet::parse_cidr(part)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an administrator may be one from where `context` says.
pub(crate) fn admitted(txn: &dyn KvTxn, context: &Context) -> Result<bool> {
    let v = crate::databases::at_home(txn, |t| crate::dbsettings::get(t, SETTING))?;
    lets_in(&v, context.client_addr)
}

/// Why not: `role`, an administrator, from `context`.
pub(crate) fn refused(code: &'static str, role: &str, context: &Context) -> Error {
    let from = context
        .client_addr
        .map_or("here".to_string(), |a| a.to_canonical().to_string());
    let mut e = if code == "42501" {
        crate::access::denied(&format!(
            "role \"{role}\" is an administrator, not from {from}"
        ))
    } else {
        Error::invalid_authorization(format!(
            "role \"{role}\" is an administrator, and administrators do not log in from {from}"
        ))
    };
    e.hint = Some(format!(
        "The server's setting {SETTING} says from where they do.  Work from afar as a \
         database's owner or another role; as an administrator, on the server's machine or \
         through an SSH tunnel to it.  On that machine: ALTER DATABASE nucleus SET {SETTING} = \
         'local, {}'.",
        context.client_addr.map_or("10.0.0.0/8".to_string(), |a| {
            let a = a.to_canonical();
            format!("{a}/{}", if a.is_ipv4() { 32 } else { 128 })
        })
    ));
    e
}

/// `ALTER DATABASE … SET superuser_from = v`: not one that shuts its own
/// session out.
pub(crate) fn may_set(v: &str) -> Result<()> {
    let who = crate::access::current();
    if lets_in(v, who.context.client_addr)? {
        return Ok(());
    }
    Err(Error::prerequisite(format!(
        "{SETTING} = '{v}' would shut this session out: it comes from {}",
        who.context
            .client_addr
            .map_or(String::new(), |a| a.to_canonical().to_string())
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_whom_they_let_in() {
        let from =
            |v: &str, a: &str| lets_in(&check(v).unwrap(), Some(a.parse().unwrap())).unwrap();
        assert!(from("any", "203.0.113.9"));
        assert!(!from("local", "203.0.113.9"));
        for local in ["127.0.0.1", "127.8.8.8", "::1", "::ffff:127.0.0.1"] {
            assert!(from("local", local), "{local}");
            assert!(from("10.0.5.0/24", local), "{local}");
        }
        assert!(lets_in("local", None).unwrap());
        assert!(from("10.0.5.0/24, 2001:db8::/32", "10.0.5.7"));
        assert!(from("10.0.5.0/24", "::ffff:10.0.5.7"));
        assert!(from("10.0.5.0/24, 2001:db8::/32", "2001:db8::7"));
        assert!(!from("10.0.5.0/24", "10.0.6.7"));
        assert_eq!(check(" 10.0.5.0/24 ").unwrap(), "local, 10.0.5.0/24");
        for bad in ["", "all", "local, any", "10.0.5.0/24,", "10.0.5.7/99"] {
            assert_eq!(check(bad).unwrap_err().code, "22023", "{bad:?}");
        }
    }
}
