// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The tables of whatever has an ODBC driver — Oracle, DB2, others — as
//! foreign tables, through a bridge (nucleus PLAN.md §M30 A15).
//!
//! ```sql
//! CREATE SERVER erp FOREIGN DATA WRAPPER odbc OPTIONS (host '127.0.0.1', dbname 'erp');
//! CREATE USER MAPPING FOR reporting SERVER erp OPTIONS (user 'READER', secret 'erp_pw');
//! IMPORT FOREIGN SCHEMA "SALES" FROM SERVER erp INTO public;
//! ```
//!
//! The bridge (`nucleus-odbc`) is a program of its own, which loads the
//! vendor's driver; this is a client of it, with no foreign code.
//! [`wire`] is what the two say to each other.

pub mod client;
pub mod sql;
pub mod wire;

pub use nucleus_sql_fdw::Encryption;
pub use sql::Odbc;

/// The connector `odbc`, its links to bridges encrypted by `encryption`.
pub fn connector(encryption: Encryption) -> nucleus_sql_fdw::Sql<Odbc> {
    nucleus_sql_fdw::Sql::new(Odbc::default(), encryption)
}
