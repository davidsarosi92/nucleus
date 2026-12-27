// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! ClickHouse's tables as foreign tables (nucleus PLAN.md §M30 A15).
//!
//! ```sql
//! CREATE SERVER there FOREIGN DATA WRAPPER clickhouse OPTIONS (host 'db.internal', dbname 'events');
//! CREATE USER MAPPING FOR reporting SERVER there OPTIONS (user 'reader', secret 'there_pw');
//! IMPORT FOREIGN SCHEMA web FROM SERVER there INTO public;
//! ```
//!
//! [`client`] speaks the HTTP interface as ClickHouse's documentation describes it;
//! [`sql`] says what is sent, in its SQL.  What it shares with the other
//! systems is `nucleus-sql-fdw`'s.

pub mod client;
pub mod sql;

pub use nucleus_sql_fdw::Encryption;
pub use sql::ClickHouse;

/// The connector `clickhouse`, its links encrypted by `encryption`.
pub fn connector(encryption: Encryption) -> nucleus_sql_fdw::Sql<ClickHouse> {
    nucleus_sql_fdw::Sql::new(ClickHouse::default(), encryption)
}
