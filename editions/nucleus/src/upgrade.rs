// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus upgrade <dir> status | check | finalize | forget-backup`
//! (PLAN.md §M29 U2): a database's level and the last upgrade's record;
//! what an open by this build would do; the level raised now (backed up
//! first), with the server stopped; the backup dropped before its time.
//! An open does the same by itself — this is for doing it, or seeing it,
//! beforehand.

use std::path::Path;

use nucleus_kv::{Options, UpgradeOptions};
use nucleus_platform::{Platform, real::RealPlatform};
use nucleus_storage::compat::unpack;
use nucleus_storage::upgrade::Status;

const USAGE: &str = "usage: nucleus upgrade <dir> status | check | finalize | forget-backup \
                     [--upgrade-backup on|off|<dir>] [--upgrade-backup-keep <duration>] \
                     [key options of nucleus keys]";

/// Runs the command.
pub fn run(args: &[String]) -> Result<(), String> {
    let [dir, command, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let mut upgrade = UpgradeOptions::default();
    let mut key_options = crate::keys::KeyOptions::default();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if key_options.take(a, &mut it)? {
            continue;
        }
        match a.strip_prefix("--") {
            Some(k @ ("upgrade-backup" | "upgrade-backup-keep")) => {
                let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
                upgrade.set(k, v)?;
            }
            _ => return Err(format!("unknown option {a}\n{USAGE}")),
        }
    }
    let platform = RealPlatform::new().map_err(|e| format!("{dir}: {e}"))?;
    let fs = platform.fs();
    let path = Path::new(dir);
    let status = || Status::read(fs, path).map_err(|e| format!("{dir}: {e}"));
    match command.as_str() {
        "status" => print_status(&status()?),
        "check" => {
            let st = status()?;
            match st.plan(fs, path, &upgrade) {
                Ok(plan) => println!("{dir}: {plan}"),
                Err(why) => return Err(format!("{dir}: {why}")),
            }
        }
        "finalize" => {
            let st = status()?;
            let before = st.versions.level;
            if before >= st.build {
                println!("{dir}: at level {before}, this build's: nothing to finalize");
                return Ok(());
            }
            upgrade.finalize = true;
            let db = crate::keys::open_database(
                dir,
                &key_options.settings(dir),
                Options {
                    upgrade,
                    ..Options::default()
                },
            )?;
            drop(db);
            let st = status()?;
            if let Some(why) = st
                .record
                .as_ref()
                .and_then(|r| r.held.clone())
                .filter(|_| st.versions.level < st.build)
            {
                return Err(format!("{dir}: stays at level {before}: {why}"));
            }
            println!(
                "{dir}: at level {} (was {before}){}",
                st.versions.level,
                match st.record.as_ref().and_then(|r| r.backup.as_ref()) {
                    Some(b) if st.versions.level > before =>
                        format!(", backed up to {}", b.display()),
                    _ => String::new(),
                }
            );
        }
        "forget-backup" => match nucleus_storage::upgrade::forget_backup(fs, path)
            .map_err(|e| format!("{dir}: {e}"))?
        {
            Some(b) => println!("{dir}: the backup {} removed", b.display()),
            None => println!("{dir}: no backup kept"),
        },
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn print_status(st: &Status) {
    let v = &st.versions;
    println!(
        "level            {} (this build writes {})",
        v.level, st.build
    );
    println!("raised by        nucleus {}", unpack(v.raised_by));
    println!("last opened by   nucleus {}", unpack(v.opened_by));
    let Some(r) = &st.record else {
        println!("last upgrade     none");
        return;
    };
    let when = |secs: u64| nucleus_platform::utc(std::time::Duration::from_secs(secs));
    println!(
        "last upgrade     level {} → {} by nucleus {}, {}",
        r.from,
        r.to,
        unpack(r.release),
        when(r.made)
    );
    if let Some(h) = &r.held {
        println!("held             {h}");
    }
    match &r.backup {
        Some(b) => println!(
            "backup           {} (made {})",
            b.display(),
            when(r.backup_made)
        ),
        None => println!("backup           none kept"),
    }
}
