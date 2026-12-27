// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Federation with another nucleus (PLAN.md §M24 X7): the `nucleus`
//! connector ([`Nucleus`]) reads a table of a nucleus server as a foreign
//! table, over the nucleus protocol (`ncp`, [`nucleus_client`]).
//!
//! ```no_run
//! use std::sync::Arc;
//! use nucleus_sql::ext::Registry;
//!
//! let mut r = Registry::builtin();
//! r.add_connector(Arc::new(nucleus_ncp_fdw::Nucleus::new(None)))?;
//! # Ok::<(), nucleus_sql::ext::Error>(())
//! ```
//!
//! ```sql
//! CREATE SERVER hq FOREIGN DATA WRAPPER nucleus OPTIONS (host 'hq.internal', dbname 'sales');
//! CREATE USER MAPPING FOR PUBLIC SERVER hq OPTIONS (user 'reader', secret 'hq_pw');
//! IMPORT FOREIGN SCHEMA public FROM SERVER hq INTO public;
//! ```
//!
//! Values cross as themselves ([`convert`]): both ends are nucleus.

pub mod connector;
pub mod convert;

pub use connector::Nucleus;
pub use nucleus_client::{Check, MakeTls};

use nucleus_sql::ext::Error;

/// A driver's error as nucleus-sql's: the remote server's SQLSTATE (both
/// ends are nucleus: its codes are this one's), the class the SQL
/// standard gives foreign data wrappers (`HV000`) for one this build does
/// not know; a failed connection `08006`, the protocol `08P01`.
pub fn remote(e: nucleus_client::Error) -> Error {
    use nucleus_client::Error as E;
    match e {
        E::Server(s) => Error {
            code: sqlstate(&s.code),
            message: format!("remote: {}", s.message),
            hint: s.hint,
            more: None,
        },
        E::Io(e) => Error {
            code: "08006",
            message: format!("remote: {e}"),
            hint: None,
            more: None,
        },
        E::Protocol(m) => Error {
            code: "08P01",
            message: format!("remote: protocol error: {m}"),
            hint: None,
            more: None,
        },
        E::Insecure(m) => Error {
            code: "08001",
            message: format!("not connected: {m}"),
            hint: Some(
                "Another nucleus is reached over TLS 1.3, its certificate checked: OPTIONS (tls \
                 'on'), with tls_ca or tls_pin for a certificate no public authority issued."
                    .into(),
            ),
            more: None,
        },
        E::Value(m) => Error {
            code: "HV000",
            message: format!("remote: {m}"),
            hint: None,
            more: None,
        },
    }
}

/// The SQLSTATEs nucleus reports, kept as they are; any other `HV000`.
fn sqlstate(code: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "08001", "08006", "08007", "08P01", "0A000", "0LP01", "21000", "22000", "22001", "22003",
        "22004", "22007", "22008", "2200H", "22011", "22012", "22013", "22014", "22016", "2201B",
        "2201G", "22023", "2202E", "2202G", "2202H", "22030", "22031", "22033", "22034", "22035",
        "22036", "22038", "22039", "2203A", "2203B", "2203C", "2203F", "2203G", "22P02", "22P04",
        "22P05", "23502", "23503", "23505", "23514", "23N01", "25001", "25006", "25P01", "25P02",
        "28000", "28P01", "2BP01", "3B001", "3D000", "3F000", "40000", "40001", "40003", "42501",
        "42601", "42602", "42701", "42702", "42703", "42704", "42710", "42712", "42803", "42804",
        "42809", "42830", "42883", "428C9", "42P01", "42P04", "42P07", "42P10", "42P16", "42P17",
        "42P19", "42P20", "53000", "53300", "53400", "54000", "54001", "55000", "55006", "55P02",
        "57014", "57P01", "58030", "72000", "XX000", "XX001",
    ];
    KNOWN
        .iter()
        .find(|&&k| k == code)
        .copied()
        .unwrap_or("HV000")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_the_remote_sqlstate() {
        let e = remote(nucleus_client::Error::Server(nucleus_client::ServerError {
            code: "22012".into(),
            message: "division by zero".into(),
            hint: Some("h".into()),
            said: Default::default(),
        }));
        assert_eq!((e.code, e.hint.as_deref()), ("22012", Some("h")));
        assert!(e.message.contains("division by zero"));
        let e = remote(nucleus_client::Error::Server(nucleus_client::ServerError {
            code: "ZZ999".into(),
            message: String::new(),
            hint: None,
            said: Default::default(),
        }));
        assert_eq!(e.code, "HV000");
        let e = remote(nucleus_client::Error::Io(
            std::io::ErrorKind::TimedOut.into(),
        ));
        assert_eq!(e.code, "08006");
    }
}
