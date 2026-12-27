// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What the connectors to other SQL systems share (nucleus PLAN.md §M30
//! A15): conditions, joins, aggregates, orders and changes written in the
//! other's SQL ([`dialect`]), the remote transaction that goes with the
//! local one, and how the link is secured — one option, `tls`, for all of
//! them ([`link`]).
//!
//! A system adds a [`Dialect`] — its quoting, its literals, which types it
//! compares as nucleus does — and a [`Link`], its protocol; [`Sql`] is
//! then its connector.
//!
//! **Correct before fast.**  Only what the other system decides exactly as
//! nucleus does is sent to it; the rest is done here, on the rows read.

mod connector;
pub mod dialect;
mod held;
pub mod http;
pub mod link;

pub use connector::Sql;
pub use dialect::Dialect;
pub use link::{Encryption, Link, Target};
