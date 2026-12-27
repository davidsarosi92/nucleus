// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Trino's tables as foreign tables (nucleus PLAN.md §M30 A15).
//!
//! ```sql
//! CREATE SERVER there FOREIGN DATA WRAPPER trino OPTIONS (host 'trino.internal', dbname 'hive');
//! CREATE USER MAPPING FOR reporting SERVER there OPTIONS (user 'reader', secret 'there_pw');
//! IMPORT FOREIGN SCHEMA web FROM SERVER there INTO public;
//! ```
//!
//! [`client`] speaks the client protocol as Trino's documentation describes it;
//! [`sql`] says what is sent, in its SQL.  What it shares with the other
//! systems is `nucleus-sql-fdw`'s.

pub mod client;
pub mod json;
pub mod sql;

pub use nucleus_sql_fdw::Encryption;
pub use sql::Trino;

/// The connector `trino`, its links encrypted by `encryption`.
pub fn connector(encryption: Encryption) -> nucleus_sql_fdw::Sql<Trino> {
    nucleus_sql_fdw::Sql::new(Trino, encryption)
}
