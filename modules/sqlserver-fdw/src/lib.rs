// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL Server's tables as foreign tables (nucleus PLAN.md §M30 A15).
//!
//! ```sql
//! CREATE SERVER erp FOREIGN DATA WRAPPER sqlserver OPTIONS (host 'sql.internal', dbname 'erp');
//! CREATE USER MAPPING FOR reporting SERVER erp OPTIONS (user 'reader', secret 'erp_pw');
//! IMPORT FOREIGN SCHEMA dbo FROM SERVER erp INTO public;
//! ```
//!
//! [`client`] speaks the Tabular Data Stream as Microsoft publishes it
//! ([MS-TDS]); [`sql`] says what is sent, in Transact-SQL.  What it shares
//! with the other systems is `nucleus-sql-fdw`'s.

pub mod client;
pub mod sql;
mod wire;

pub use nucleus_sql_fdw::Encryption;
pub use sql::SqlServer;

/// The connector `sqlserver`, its links encrypted by `encryption`.
pub fn connector(encryption: Encryption) -> nucleus_sql_fdw::Sql<SqlServer> {
    nucleus_sql_fdw::Sql::new(SqlServer::default(), encryption)
}
