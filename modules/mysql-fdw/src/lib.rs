// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! MySQL's and MariaDB's tables as foreign tables (nucleus PLAN.md §M30
//! A15).
//!
//! ```sql
//! CREATE SERVER shop FOREIGN DATA WRAPPER mysql
//!     OPTIONS (host 'db.internal', dbname 'shop');
//! CREATE USER MAPPING FOR reporting SERVER shop OPTIONS (user 'reader', secret 'shop_pw');
//! IMPORT FOREIGN SCHEMA shop FROM SERVER shop INTO public;
//! ```
//!
//! [`client`] speaks the client/server protocol as MySQL and MariaDB
//! document it; [`sql`] says what is sent, in their SQL.  What the two
//! systems share with the others is `nucleus-sql-fdw`'s.

pub mod client;
pub mod sql;

pub use nucleus_sql_fdw::Encryption;
pub use sql::MySql;

/// The connector `mysql`, its links encrypted by `encryption`.
pub fn connector(encryption: Encryption) -> nucleus_sql_fdw::Sql<MySql> {
    nucleus_sql_fdw::Sql::new(MySql::default(), encryption)
}
