// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Commit tokens (PLAN.md §M17.5 R3): what a client reads its own writes
//! on a replica with.
//!
//! `nc_last_commit()` is the session's newest commit — or, after a
//! transaction that wrote nothing, the snapshot it read — as a `bigint`
//! (0: none yet).  Given to a replica, `nc_wait_commit(token, ms)` waits
//! until a snapshot there sees that commit, or `ms` milliseconds (at most
//! an hour), and says whether it does: a statement after it — in a
//! transaction begun after it — reads at least what the token's session
//! had.  (CockroachDB's causality tokens, PostgreSQL 19's `WAIT FOR LSN`,
//! MySQL's `WAIT_FOR_EXECUTED_GTID_SET`; here a commit's timestamp is the
//! same on the primary and its replicas, so the token is that.)

use std::cell::Cell;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::ext::{Arg, CallContext, Registry, Returns, ScalarFunction, Signature, Volatility};
use crate::types::{DataType, Value};

thread_local! {
    static LAST: Cell<u64> = const { Cell::new(0) };
}

/// Runs `f` with `last` as the session's newest commit for
/// `nc_last_commit()`.
pub(crate) fn with_last<T>(last: u64, f: impl FnOnce() -> T) -> T {
    let before = LAST.with(|l| l.replace(last));
    let out = f();
    LAST.with(|l| l.set(before));
    out
}

/// `nc_last_commit()`.
struct LastCommit;

/// `nc_wait_commit(token, ms)`.
struct WaitCommit;

/// The longest wait.
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// Registers `nc_last_commit` and `nc_wait_commit`.
pub fn register(r: &mut Registry) -> Result<()> {
    r.add_function(&["nc_last_commit"], Arc::new(LastCommit))?;
    r.add_function(&["nc_wait_commit"], Arc::new(WaitCommit))?;
    Ok(())
}

impl ScalarFunction for LastCommit {
    fn name(&self) -> &str {
        "nc_last_commit"
    }

    fn arity(&self) -> RangeInclusive<usize> {
        0..=0
    }

    fn resolve(&self, _: &[crate::ext::ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![],
            Returns::Type(Some(DataType::BigInt)),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    fn call(&self, _: &CallContext<'_>, _: &[Value]) -> Result<Value> {
        let last = LAST.with(Cell::get);
        Ok(Value::Int(i64::try_from(last).unwrap_or(i64::MAX)))
    }
}

impl ScalarFunction for WaitCommit {
    fn name(&self) -> &str {
        "nc_wait_commit"
    }

    fn arity(&self) -> RangeInclusive<usize> {
        2..=2
    }

    fn resolve(&self, _: &[crate::ext::ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![
                Arg::Untyped(DataType::BigInt),
                Arg::Untyped(DataType::BigInt),
            ],
            Returns::Type(Some(DataType::Bool)),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Volatile
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let (Value::Int(token), Value::Int(ms)) = (&args[0], &args[1]) else {
            return Ok(Value::Null);
        };
        if *token < 0 {
            return Err(Error::invalid_parameter(format!(
                "{token} is not a commit token"
            )));
        }
        let wait = Duration::from_millis((*ms).max(0) as u64).min(MAX_WAIT);
        let mut there = false;
        crate::cancel::wait(wait, crate::budget::check_deadline, |slice| {
            there = cx.txn().wait_commit(*token as u64, slice)?;
            Ok(there)
        })?;
        Ok(Value::Bool(there))
    }
}
