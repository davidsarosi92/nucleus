// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus promote` (PLAN.md §M17.5 R4): makes a running replica the
//! primary of a new epoch — `SELECT nc_promote()` over the connection.

use crate::sql::{Res, Target};

type Result<T> = std::result::Result<T, String>;

const USAGE: &str = "\
usage: nucleus promote [connection options of nucleus sql]
  makes the replica server it connects to (as a superuser) the primary of
  a new epoch: it stops following and takes writes. Its old primary must
  not take writes any more: stop it first (in asynchronous replication,
  what it committed that the replica did not have is lost); a replica of
  the new epoch that reaches it makes it step down.
";

pub fn run(args: &[String]) -> Result<()> {
    let mut target = Target::new("nucleus promote");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
        if a == "--help" {
            print!("{USAGE}");
            return Ok(());
        }
        if !target.option(a, &mut value)? {
            return Err(format!("unknown option {a}\n{USAGE}"));
        }
    }
    let mut b = target.open()?;
    let r = (|| {
        for r in b.execute("SELECT nc_promote()")? {
            match r {
                Ok(Res::Rows(t)) => {
                    let epoch = t
                        .rows
                        .first()
                        .and_then(|row| row.first().cloned().flatten())
                        .unwrap_or_default();
                    println!("promoted: the primary of epoch {epoch}");
                }
                Ok(Res::Command(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    })();
    b.close()?;
    r
}
