// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus restore <repository> <dir> [--at <when>]` (PLAN.md §M14.24
//! R6, §M14.18 O3): a new database from the backups `BACKUP TO` wrote —
//! the last, or the last by then.

use std::sync::Arc;

use nucleus_kv::{Kv, Options};
use nucleus_server::keyring::Keyring;
use nucleus_server::subject_keyfile::SubjectKeyFile;

/// Runs the command.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut positional = Vec::new();
    let mut keys = None::<String>;
    let mut backup_key = None::<String>;
    let mut test = false;
    let mut until = nucleus_sql::backup::Until::Latest;
    let mut key_options = crate::keys::KeyOptions::default();
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        if key_options.take(a, &mut rest)? {
            continue;
        }
        match a.as_str() {
            "--subject-keys" => {
                keys = Some(rest.next().ok_or("--subject-keys needs a file")?.clone());
            }
            "--test" => test = true,
            "--backup-key" => {
                backup_key = Some(rest.next().ok_or("--backup-key needs a file")?.clone());
            }
            "--at" => {
                until = at(rest
                    .next()
                    .ok_or("--at needs a commit, a backup or a time")?)?
            }
            s if s.starts_with("--") => return Err(format!("restore: unknown option {s}")),
            _ => positional.push(a.clone()),
        }
    }
    if test {
        let [backup] = positional.as_slice() else {
            return Err(
                "usage: nucleus restore <repository> --test [--subject-keys <file>] \
                        [--backup-key <file>]"
                    .into(),
            );
        };
        if until != nucleus_sql::backup::Until::Latest {
            return Err("restore: --test tests the last backup (no --at)".into());
        }
        nucleus_server::backups::load_key(backup_key.as_deref())?;
        return test_restore(&absolute(backup)?, keys, &key_options);
    }
    let [backup, dir] = positional.as_slice() else {
        return Err(
            "usage: nucleus restore <repository> <dir> [--at <commit|backup|time>] \
             [--subject-keys <file>] [--backup-key <file>]"
                .into(),
        );
    };
    nucleus_server::backups::load_key(backup_key.as_deref())?;
    if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "restore: {dir} is not empty: a backup is restored into a new database"
        ));
    }
    let backup = absolute(backup)?;
    // A database made here and not restored is removed again.
    let made = !std::path::Path::new(dir).exists();
    let r = restore_into(dir, &backup, keys, &until, &key_options);
    if r.is_err() && made {
        let _ = std::fs::remove_dir_all(dir);
    }
    r
}

/// A URL is a module's repository (s3://…); a path is made absolute (not
/// canonicalized: on Windows that is a `\\?\` path).
fn absolute(backup: &str) -> Result<String, String> {
    if backup.contains("://") {
        return Ok(backup.to_string());
    }
    if !std::path::Path::new(backup).exists() {
        return Err(format!("restore: no repository at {backup}"));
    }
    Ok(std::path::absolute(backup)
        .map_err(|e| format!("{backup}: {e}"))?
        .to_string_lossy()
        .into_owned())
}

/// `--test` (PLAN.md §M14.18 O4): the last backup restored into a
/// database of its own in the temporary directory, checked, removed.
fn test_restore(
    backup: &str,
    keys: Option<String>,
    key_options: &crate::keys::KeyOptions,
) -> Result<(), String> {
    let scratch = std::env::temp_dir().join(format!("nucleus-restore-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let r = (|| {
        let d = scratch.to_string_lossy();
        let db = crate::keys::open_database(&d, &key_options.settings(&d), Options::default())?;
        let kv: Arc<dyn Kv> = Arc::new(db);
        // The root, for a backup whose keys it wrapped (§M14.30 K1).
        let ring = set_custody(&d, &kv, key_options)?;
        if let Some(path) = keys {
            let carried =
                nucleus_sql::backup::carried_keys(&kv, backup, &nucleus_sql::backup::Until::Latest)
                    .map_err(|e| e.message)?;
            take_keys(&ring, ring.root(false)?, &carried)?;
            nucleus_sql::subject_keys::set_subject_keys(Some(Arc::new(SubjectKeyFile::sealed(
                std::path::PathBuf::from(path),
                Arc::clone(&kv),
                ring,
            ))));
        }
        let r = nucleus_sql::backup::restore_test(&kv, &kv, &crate::sql::registry(), backup);
        nucleus_sql::keys::set_custody(None);
        nucleus_sql::subject_keys::set_subject_keys(None);
        r.map_err(|e| e.message)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    let d = scratch.to_string_lossy();
    for what in ["keyring", "root-key"] {
        let _ = std::fs::remove_file(nucleus_server::keyring::beside(&d, what));
    }
    match r? {
        None => Err(format!("restore: {backup} holds no finished backup")),
        Some(t) if t.problems.is_empty() => {
            println!(
                "restore test of {}: it holds (commit {}, {} backup{}, {} entries, {} indexes \
                 rebuilt, consistent, the audit chain intact)",
                t.backup,
                t.restored.commit,
                t.restored.backups,
                if t.restored.backups == 1 { "" } else { "s" },
                t.restored.entries,
                t.restored.indexes
            );
            Ok(())
        }
        Some(t) => Err(format!(
            "restore test of {} FAILED:\n  {}",
            t.backup,
            t.problems.join("\n  ")
        )),
    }
}

/// The key hierarchy of the database restored into `dir`, as the custody
/// for the restore: its root (`--root-key` …) unwraps a backup's key.
fn set_custody(
    dir: &str,
    kv: &Arc<dyn Kv>,
    key_options: &crate::keys::KeyOptions,
) -> Result<Arc<Keyring>, String> {
    let ring = Arc::new(Keyring::new(dir, key_options.settings(dir), Arc::clone(kv)));
    nucleus_sql::keys::set_custody(Some(ring.clone() as Arc<dyn nucleus_sql::keys::Custody>));
    Ok(ring)
}

/// The data keys `carried` (a backup's, wrapped) taken into `ring` when
/// `root` wrapped them: their purposes.
fn take_keys(
    ring: &Keyring,
    root: Option<Arc<dyn nucleus_server::keyring::KeyProvider>>,
    carried: &[(String, String, Vec<u8>)],
) -> Result<Vec<String>, String> {
    let mut taken = Vec::new();
    for (purpose, root_id, blob) in carried {
        match &root {
            Some(root) if root.id() == *root_id => {
                ring.import(purpose, &root.unwrap(purpose, blob)?)?;
                taken.push(purpose.clone());
            }
            _ => eprintln!(
                "nucleus: the backup holds the key for {purpose} wrapped by the root key \
                 {root_id}: restore with that root (--root-key …) to take it in"
            ),
        }
    }
    Ok(taken)
}

fn restore_into(
    dir: &str,
    backup: &str,
    keys: Option<String>,
    until: &nucleus_sql::backup::Until,
    key_options: &crate::keys::KeyOptions,
) -> Result<(), String> {
    let db = crate::keys::open_database(dir, &key_options.settings(dir), Options::default())?;
    let kv: Arc<dyn Kv> = Arc::new(db.clone());
    let ring = set_custody(dir, &kv, key_options)?;
    let path = keys.map_or_else(|| SubjectKeyFile::beside(dir), Into::into);
    let r = restore_one("", backup, path, until, &kv, &ring, &ring);
    let r = r.and_then(|r| restore_others(dir, backup, r.time, &db, &kv, &ring, key_options));
    // The keys' stores hold on to the database: let them go.
    nucleus_sql::subject_keys::set_subject_keys(None);
    nucleus_sql::keys::set_custody(None);
    r
}

/// The databases beside the main one, restored just before (PLAN.md §M30
/// A11): each from its own repository in the server's, `backup`, as it was
/// when the main one's backup was made (`time`).  One with no backup by
/// then is taken off the list, and said.
fn restore_others(
    dir: &str,
    backup: &str,
    time: u64,
    main: &nucleus_kv::Database,
    kv: &Arc<dyn Kv>,
    ring: &Arc<Keyring>,
    key_options: &crate::keys::KeyOptions,
) -> Result<(), String> {
    use nucleus_sql::backup::Until;
    let listed = nucleus_sql::databases::beside(kv).map_err(|e| e.message)?;
    if listed.is_empty() {
        return Ok(());
    }
    main.raise_level(nucleus_storage::compat::SEVERAL_DATABASES)
        .map_err(|e| e.to_string())?;
    let settings = crate::databases::settings(dir, ring, key_options)?;
    for (id, name, _) in listed {
        let from = nucleus_sql::backup::repository_of(backup, id);
        let until = Until::Time(time);
        let there = nucleus_sql::backup::last_backup(kv, &from).is_ok_and(|l| l.is_some())
            && nucleus_sql::backup::carried_keys(kv, &from, &until).is_ok();
        if !there {
            eprintln!(
                "nucleus: database {name} is left out: {from} holds no backup of it from before \
                 the server's"
            );
            nucleus_sql::databases::strike(kv, id).map_err(|e| e.message)?;
            continue;
        }
        let keys_at = crate::databases::keys_at(dir, id);
        let path = crate::databases::path_of(dir, id);
        std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let db = crate::keys::open_database_with(
            &path.to_string_lossy(),
            &keys_at,
            &settings,
            Options::default(),
        )?;
        let db: Arc<dyn Kv> = Arc::new(db);
        let its = Arc::new(Keyring::new(&keys_at, settings.clone(), Arc::clone(&db)));
        nucleus_sql::keys::set_custody(Some(Arc::new(crate::keys::Under {
            ring: Arc::clone(&its),
            server: Arc::clone(ring),
        })));
        let subjects = nucleus_server::keyring::beside(&keys_at, "subject-keys");
        restore_one(
            &format!("database {name}: "),
            &from,
            subjects,
            &until,
            &db,
            &its,
            ring,
        )?;
    }
    Ok(())
}

/// Database `kv`, new, from the backups at `backup`; its keyring is
/// `ring`, and `server`'s root wrapped the keys the backup carries.  What
/// is said of it begins with `what`.
fn restore_one(
    what: &str,
    backup: &str,
    subject_keys: std::path::PathBuf,
    until: &nucleus_sql::backup::Until,
    kv: &Arc<dyn Kv>,
    ring: &Arc<Keyring>,
    server: &Keyring,
) -> Result<nucleus_sql::backup::Restored, String> {
    if !subject_keys.exists() {
        eprintln!(
            "nucleus: {what}no file of subject keys at {}: the rows of subjects are left out \
             (--subject-keys names the file)",
            subject_keys.display()
        );
    }
    // The data keys the backup carried, wrapped by the root: into the
    // restored database's keyring first — the subject keys' table sealed
    // with one of them opens then (§M14.30 K1d).
    let carried = nucleus_sql::backup::carried_keys(kv, backup, until).map_err(|e| e.message)?;
    let taken = take_keys(ring, server.root(false)?, &carried)?;
    nucleus_sql::subject_keys::set_subject_keys(Some(Arc::new(SubjectKeyFile::sealed(
        subject_keys,
        Arc::clone(kv),
        Arc::clone(ring),
    ))));
    let r = nucleus_sql::backup::restore_to(kv, &crate::sql::registry(), backup, until)
        .map_err(|e| format!("{what}{}", e.message))?;
    if !taken.is_empty() {
        println!(
            "{what}keys: {} in {}, wrapped by the root ({}) — start the database with it",
            taken.join(", "),
            ring.path().display(),
            server.root(false)?.map_or(String::new(), |r| r.describe())
        );
    }
    println!(
        "{what}restored commit {} from {} backup{}: {} entries ({} opened), {} deleted, \
         {} indexes rebuilt; left out {} entries of forgotten subjects, blanked {} audit \
         details, set {} references",
        r.commit,
        r.backups,
        if r.backups == 1 { "" } else { "s" },
        r.entries,
        r.opened,
        r.deleted,
        r.indexes,
        r.omitted,
        r.blanked,
        r.nulled
    );
    Ok(r)
}

/// `--at`'s value: a commit (a number), a backup (its directory's name,
/// `000003-incr`) or a time (`2026-11-15 14:05:00+01`; UTC without a zone).
fn at(s: &str) -> Result<nucleus_sql::backup::Until, String> {
    use nucleus_sql::backup::Until;
    if let Ok(n) = s.parse::<u64>() {
        return Ok(Until::Commit(n));
    }
    if s.len() > 7 && s.as_bytes()[6] == b'-' && s[..6].bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Until::Name(s.to_string()));
    }
    let ts = nucleus_sql::datetime::parse_timestamp(s, true)
        .map_err(|e| format!("--at {s}: not a commit, a backup or a time ({})", e.message))?;
    let unix = ts + nucleus_sql::datetime::UNIX_TO_PG_MICROS;
    u64::try_from(unix)
        .map(Until::Time)
        .map_err(|_| format!("--at {s}: before 1970"))
}
