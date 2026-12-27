// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus init <dir> [--user <name>]`: claims a database — creates its
//! first administrator, with a password from `NUCLEUS_PASSWORD` or read
//! from standard input (PLAN.md §M14.25), or, given none, one made and
//! shown once (§M14.17 E2).  From then on the catalog's roles decide who
//! logs in, not the server's `--user` / `--password`.

use std::io::BufRead;
use std::sync::Arc;

use nucleus_kv::{Kv, Options, TxnOptions};
use nucleus_sql::Session;

pub fn run(args: &[String]) -> Result<(), String> {
    let dir = args
        .first()
        .ok_or("usage: nucleus init <dir> [--user <name>] [--superuser-from <where>]")?;
    let mut user = "admin".to_string();
    let mut from = LOCAL.to_string();
    let mut rest = args[1..].iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--user" => user = rest.next().ok_or("--user needs a name")?.clone(),
            "--superuser-from" => {
                from = rest.next().ok_or("--superuser-from needs a value")?.clone();
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    let password = ask(&user)?;
    let (password, made) = claim(dir, &user, password, &from)?.ok_or_else(|| {
        format!("{dir} already has an administrator; log in as one to add others")
    })?;
    println!("created the administrator {user}");
    if made {
        println!("its password, shown this once: {password}");
    }
    println!("start the server:  nucleus server {dir}");
    println!("then connect:      nucleus sql -U {user} --password <its password>");
    if from == LOCAL {
        println!(
            "administrators log in on this machine only; for others:\n                   \
             ALTER DATABASE nucleus SET superuser_from = 'local, 10.0.5.0/24' (or 'any')"
        );
    }
    Ok(())
}

/// Where administrators log in from in a database newly claimed (the
/// setting `superuser_from`, [`nucleus_sql::superusers`]).
pub const LOCAL: &str = "local";

/// The password for `user`: `NUCLEUS_PASSWORD`'s, or read from standard
/// input; `None`: none given.
pub fn ask(user: &str) -> Result<Option<String>, String> {
    let password = match std::env::var("NUCLEUS_PASSWORD") {
        Ok(p) => p,
        Err(_) => {
            eprint!("password for {user} (empty: one made for you): ");
            let mut line = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            line.trim_end_matches(['\r', '\n']).to_string()
        }
    };
    Ok((!password.is_empty()).then_some(password))
}

/// Claims the database in `dir`: its first administrator `user`, with
/// `password` or, given none, one made from the system's randomness (20
/// letters and digits, 116 bits).  The password, and whether it was made;
/// `None` if the database has an administrator already (left as it is).
/// Administrators log in from `from` alone (`superuser_from`).
pub fn claim(
    dir: &str,
    user: &str,
    password: Option<String>,
    from: &str,
) -> Result<Option<(String, bool)>, String> {
    let db = crate::keys::open_database(
        dir,
        &crate::keys::KeyOptions::default().settings(dir),
        Options::default(),
    )?;
    let kv: Arc<dyn Kv> = Arc::new(db);
    let (password, made) = or_made(kv.as_ref(), password);
    {
        let txn = kv
            .begin(TxnOptions::read_only())
            .map_err(|e| e.to_string())?;
        if !nucleus_sql::roles::unclaimed(&*txn).map_err(|e| e.to_string())? {
            return Ok(None);
        }
    }
    let quote = |s: &str| s.replace('"', "\"\"");
    let mut s = Session::new(kv);
    s.execute(&format!(
        "CREATE USER \"{}\" SUPERUSER PASSWORD '{}'",
        quote(user),
        password.replace('\'', "''")
    ))
    .and_then(|_| {
        s.execute(&format!(
            "ALTER DATABASE nucleus SET superuser_from = '{}'",
            from.replace('\'', "''")
        ))
    })
    .map_err(|e| e.to_string())?;
    Ok(Some((password, made)))
}

/// `password`, or, none given, one made; whether it was.
pub fn or_made(kv: &dyn Kv, password: Option<String>) -> (String, bool) {
    // None given: 20 letters and digits from the system's randomness
    // (116 bits).
    let made = password.is_none();
    let password = if let Some(p) = password {
        p
    } else {
        const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut out = String::new();
        while out.len() < 20 {
            let mut b = [0u8; 32];
            kv.random_bytes(&mut b);
            // Rejection sampling: no letter more likely than another.
            let limit = 256 - 256 % ALPHABET.len();
            out.extend(
                b.iter()
                    .filter(|&&x| (x as usize) < limit)
                    .map(|&x| ALPHABET[x as usize % ALPHABET.len()] as char),
            );
        }
        out.truncate(20);
        out
    };
    (password, made)
}
