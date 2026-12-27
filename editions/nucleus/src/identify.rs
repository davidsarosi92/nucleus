// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus identify`: whether nucleus answers at an address, asked
//! without a login (PLAN.md §M30 A12).

use std::time::Duration;

use nucleus_client::{Found, identify};

const WAIT: Duration = Duration::from_secs(5);

pub fn run(args: &[String]) -> Result<(), String> {
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        return Err("usage: nucleus identify <host[:port]> …".into());
    }
    let mut failed = 0;
    for a in args {
        let (host, port) = crate::sql::host_port(a)?;
        let port = port.unwrap_or(nucleus_client::DEFAULT_PORT);
        match identify(&host, port, WAIT) {
            Ok(Found::Nucleus(i)) => println!(
                "{host}:{port}: nucleus{}, protocol {}–{}, {}",
                i.release.map_or(String::new(), |r| format!(" {r}")),
                i.oldest,
                i.newest,
                if i.tls { "TLS" } else { "no TLS" }
            ),
            Ok(_) => println!("{host}:{port}: nucleus, from before 0.5.0"),
            Err(e) => {
                failed += 1;
                println!("{host}:{port}: {e}");
            }
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} of {} did not answer as nucleus", args.len())),
    }
}
