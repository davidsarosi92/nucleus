// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! Sync between a device and a server (PLAN.md §M16.7, DOCS §8.48).
//!
//! The device is a nucleus of its own — embedded in the application, or
//! a server near it — reached through a [`Client`] like any other; the
//! state and the rules are in the two engines, and this module only
//! carries one's answer to the other.
//!
//! ```no_run
//! use nucleus_client::{Client, Config, sync};
//!
//! # fn device() -> Client { unimplemented!() }
//! let mut device = device(); // e.g. Client::over(Box::new(db.connect()?), config)
//! let mut server = Client::connect(Config::default())?;
//! device.execute("SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1", &[])?;
//! sync::round(&mut device, &mut server, None)?;
//! // Writes made on the device go with the next round; refused ones
//! // are in `nc_sync_refused`.
//! # Ok::<(), nucleus_client::Error>(())
//! ```

use crate::{Client, Error, Value};

/// One exchange: the device's request (`SYNC REQUEST`), the server's
/// answer to it (`SYNC $1`), the answer applied on the device (`SYNC
/// APPLY $1`).  With `wait_ms`, a server with nothing to send waits up to
/// that long for a change to the device's shapes.
///
/// A large shape's first copy comes in parts: then this is as many
/// exchanges as it takes, each part kept as it comes, so that after a
/// failure the next round goes on from there.
///
/// A failure on the way loses nothing: the device keeps its writes until
/// an answer it applied says what became of them, and the server applies
/// a write sent again only once.  So after an error the round is simply
/// run again.
pub fn round(device: &mut Client, server: &mut Client, wait_ms: Option<u32>) -> Result<(), Error> {
    let request = match wait_ms {
        Some(ms) => one(device, &format!("SYNC REQUEST WAIT {ms}"), &[])?,
        None => one(device, "SYNC REQUEST", &[])?,
    };
    let answer = one(server, "SYNC $1", &[Value::Text(request)])?;
    let mut tag = device
        .execute("SYNC APPLY $1", &[Value::Text(answer)])?
        .command;
    while tag == "SYNC APPLY MORE" {
        let request = one(device, "SYNC REQUEST", &[])?;
        let answer = one(server, "SYNC $1", &[Value::Text(request)])?;
        tag = device
            .execute("SYNC APPLY $1", &[Value::Text(answer)])?
            .command;
    }
    Ok(())
}

/// Rounds until the device has nothing left to send (at most `rounds`);
/// whether it got there.
pub fn settle(device: &mut Client, server: &mut Client, rounds: u32) -> Result<bool, Error> {
    for _ in 0..rounds {
        round(device, server, None)?;
        if pending(device)? == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The device's writes not yet answered by the server.
pub fn pending(device: &mut Client) -> Result<i64, Error> {
    match one_value(device, "SELECT count(*) FROM nc_catalog.sync_outbox", &[])? {
        Value::Int(n) => Ok(n),
        other => Err(Error::Protocol(format!("a count of {other:?}"))),
    }
}

/// The one value of a one-row statement, as text (`json` as its text).
fn one(c: &mut Client, sql: &str, params: &[Value]) -> Result<String, Error> {
    match one_value(c, sql, params)? {
        Value::Json(s) | Value::Text(s) => Ok(s),
        other => Err(Error::Protocol(format!(
            "{sql}: json expected, not {other:?}"
        ))),
    }
}

fn one_value(c: &mut Client, sql: &str, params: &[Value]) -> Result<Value, Error> {
    c.rows(sql, params)?
        .pop()
        .and_then(|mut r| r.pop())
        .ok_or_else(|| Error::Protocol(format!("{sql}: no row")))
}
