// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus admin add | password <dir> <name>` (PLAN.md §M30 A11): the way
//! back in when nobody can log in as an administrator any more.  On the
//! server's own machine, on its directory, with the server stopped (the
//! directory's lock says so) — never over a connection.  Who may write the
//! directory could read all of it already.  Recorded in the audit log.

use std::sync::Arc;

use nucleus_kv::{Kv, Options, TxnOptions};
use nucleus_sql::Session;

const USAGE: &str = "usage: nucleus admin add <dir> <name>       a new administrator
       nucleus admin password <dir> <name>  another password for one
(the server stopped; the password from NUCLEUS_PASSWORD or standard input, or,
none given, one made and shown once; the root key's options of nucleus server)";

pub fn run(args: &[String]) -> Result<(), String> {
    let mut keys = crate::keys::KeyOptions::default();
    let mut words = Vec::new();
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        if keys.take(a, &mut rest)? {
            continue;
        }
        if a.starts_with("--") {
            return Err(format!("admin: unknown option {a}\n{USAGE}"));
        }
        words.push(a.as_str());
    }
    let (add, dir, name) = match words[..] {
        ["add", dir, name] => (true, dir, name),
        ["password", dir, name] => (false, dir, name),
        _ => return Err(USAGE.into()),
    };
    if !std::path::Path::new(dir).join("data").exists() {
        return Err(format!("admin: {dir} is no database's directory"));
    }
    let db = crate::keys::open_database(dir, &keys.settings(dir), Options::default())
        .map_err(|e| format!("{e} (is the server stopped?)"))?;
    let kv: Arc<dyn Kv> = Arc::new(db);
    let there = {
        let txn = kv
            .begin(TxnOptions::read_only())
            .map_err(|e| e.to_string())?;
        nucleus_sql::roles::get(&*txn, name).map_err(|e| e.message)?
    };
    match &there {
        Some(_) if add => {
            return Err(format!(
                "admin: there is a role {name} already: another name, or `nucleus admin password`"
            ));
        }
        None if !add => return Err(format!("admin: there is no role {name}")),
        Some(r) if !r.superuser => {
            return Err(format!(
                "admin: {name} is not an administrator: `nucleus admin add` makes one, who can \
                 then change its password"
            ));
        }
        _ => {}
    }
    let (password, made) = crate::init::or_made(kv.as_ref(), crate::init::ask(name)?);
    let mut s = Session::new(kv);
    s.execute(&format!(
        "{} ROLE \"{}\" {} LOGIN PASSWORD '{}' VALID UNTIL 'infinity'",
        if add { "CREATE" } else { "ALTER" },
        name.replace('"', "\"\""),
        if add { "SUPERUSER" } else { "" },
        password.replace('\'', "''")
    ))
    .map_err(|e| e.to_string())?;
    println!(
        "{} {name}",
        if add {
            "created the administrator"
        } else {
            "changed the password of the administrator"
        }
    );
    if made {
        println!("its password, shown this once: {password}");
    }
    Ok(())
}
