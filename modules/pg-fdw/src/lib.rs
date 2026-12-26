// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Federation with PostgreSQL (PLAN.md §M24): a client of PostgreSQL's
//! frontend/backend protocol v3 ([`client`]), its text values read as
//! nucleus's ([`convert`]), and the quoting for the SQL it sends
//! ([`quote`]).
//!
//! ```no_run
//! use nucleus_pg_fdw::client::{Client, Config, Isolation};
//!
//! let mut pg = Client::connect(&Config {
//!     host: "db.example".into(),
//!     user: "reader".into(),
//!     password: Some("…".into()),
//!     database: "shop".into(),
//!     ..Config::default()
//! })?;
//! pg.begin(Isolation::RepeatableRead, true)?;
//! let snapshot = pg.export_snapshot()?; // for parallel readers
//! for row in pg.query_iter("SELECT id, total FROM public.orders", &[], 10_000)? {
//!     let row = row?;
//!     // …
//! }
//! pg.commit()?;
//! # Ok::<(), nucleus_pg_fdw::client::Error>(())
//! ```

pub mod client;
pub mod connector;
pub mod convert;
mod live;
pub mod quote;

pub use client::{Client, Config, Error, SslMode};
pub use connector::Postgres;

/// A client error as nucleus-sql's: the server's SQLSTATE where nucleus
/// knows it, else the class the SQL standard gives foreign data wrappers
/// (`HV000`); a failed connection `08006`.
impl From<client::Error> for nucleus_sql::ext::Error {
    fn from(e: client::Error) -> Self {
        use client::Error as E;
        let code = match &e {
            E::Server(s) => sqlstate(&s.code),
            E::Io(_) | E::Timeout | E::Closed | E::Broken | E::Tls(_) => "08006",
            E::Auth(_) => "28000",
            E::Protocol(_) => "08P01",
            E::RolledBack => "40000",
            E::Argument(_) | E::Callback(_) => "HV000",
        };
        nucleus_sql::ext::Error {
            code,
            message: format!("remote: {e}"),
            hint: e.server().and_then(|s| s.hint.clone()),
            more: None,
        }
    }
}

/// The SQLSTATEs passed through as they are; the rest become `HV000`.
fn sqlstate(code: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "22001", "22003", "22007", "22008", "22012", "22P02", "23502", "23503", "23505", "23514",
        "25006", "28000", "28P01", "3D000", "40001", "40P01", "42501", "42601", "42703", "42883",
        "42P01", "53300", "57014", "57P01",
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
    fn errors_as_nucleus_errors() {
        let e = client::Error::Server(Box::new(client::ServerError {
            severity: "ERROR".into(),
            code: "22012".into(),
            message: "division by zero".into(),
            ..Default::default()
        }));
        let n: nucleus_sql::ext::Error = e.into();
        assert_eq!(n.code, "22012");
        assert!(n.message.contains("division by zero"));
        let n: nucleus_sql::ext::Error = client::Error::Timeout.into();
        assert_eq!(n.code, "08006");
        let e = client::Error::Server(Box::new(client::ServerError {
            code: "XX123".into(),
            ..Default::default()
        }));
        assert_eq!(nucleus_sql::ext::Error::from(e).code, "HV000");
    }
}
