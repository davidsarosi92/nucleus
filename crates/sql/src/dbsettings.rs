// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The database's settings (PLAN.md §M14.25): `ALTER DATABASE nucleus SET
//! name = value | RESET name`, kept in the catalog (`00 11 <name>`), shown
//! in `nc_catalog.database_settings`.  Each is checked when set, and has a
//! default.

use nucleus_kv::KvTxn;

use crate::error::{Error, Result};

const SETTINGS: [u8; 2] = [0x00, 0x11];

/// A setting the database knows.
pub struct Known {
    /// Its name.
    pub name: &'static str,
    /// Its value when not set.
    pub default: &'static str,
    /// What it does.
    pub description: &'static str,
    check: fn(&str) -> Result<String>,
}

fn whole(v: &str) -> Result<String> {
    v.trim()
        .parse::<u32>()
        .map(|n| n.to_string())
        .map_err(|_| Error::invalid_parameter(format!("\"{v}\" is not a whole number")))
}

fn positive(v: &str) -> Result<String> {
    match whole(v)?.as_str() {
        "0" => Err(Error::invalid_parameter("it must be at least 1")),
        n => Ok(n.to_string()),
    }
}

fn batch_text(v: &str) -> Result<String> {
    batch(v).map(|n| n.to_string())
}

/// A `batch_size`: rows, at most 65536.
pub fn batch(v: &str) -> Result<usize> {
    let n: usize = whole(v.trim().trim_matches('\''))?.parse().expect("whole");
    if n > 1 << 16 {
        return Err(Error::invalid_parameter("batch_size is at most 65536"));
    }
    Ok(n)
}

fn workers_text(v: &str) -> Result<String> {
    workers(v).map(|n| n.to_string())
}

/// A `parallel_workers`: 0 (automatic) to 256.
pub fn workers(v: &str) -> Result<usize> {
    let n: usize = whole(v.trim().trim_matches('\''))?.parse().expect("whole");
    if n > 256 {
        return Err(Error::invalid_parameter("parallel_workers is at most 256"));
    }
    Ok(n)
}

fn reach(v: &str) -> Result<String> {
    match crate::access::Reach::named(v.trim().trim_matches('\'')) {
        Some(r) => Ok(r.word().into()),
        None => Err(Error::invalid_parameter("it is database, server or remote")),
    }
}

fn none_or_all(v: &str) -> Result<String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "none" => Ok("none".into()),
        "all" => Ok("all".into()),
        _ => Err(Error::invalid_parameter("it is none or all")),
    }
}

fn list(v: &str) -> Result<String> {
    Ok(v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(","))
}

/// URL prefixes, comma-separated, each `http://` or `https://` and a
/// host.
fn url_list(v: &str) -> Result<String> {
    let v = list(v.trim().trim_matches('\''))?;
    for u in v.split(',').filter(|u| !u.is_empty()) {
        match crate::models::split_url(u) {
            Some((_, host, _)) if !host.is_empty() => {}
            _ => {
                return Err(Error::invalid_parameter(format!(
                    "{u} is not an http:// or https:// URL with a host"
                )));
            }
        }
    }
    Ok(v)
}

/// `prefix = secret` pairs, comma-separated (§M24.5 Y3): a place of
/// foreign data (a directory, a URL) and the secret a read under it
/// takes.
fn secret_scopes(v: &str) -> Result<String> {
    let v = list(v.trim().trim_matches('\''))?;
    let mut out = Vec::new();
    for pair in v.split(',').filter(|p| !p.is_empty()) {
        match pair.rsplit_once('=') {
            Some((p, s)) if !p.trim().is_empty() && !s.trim().is_empty() => {
                out.push(format!("{} = {}", p.trim(), s.trim()));
            }
            _ => {
                return Err(Error::invalid_parameter(format!(
                    "{pair} is not prefix = secret"
                )));
            }
        }
    }
    Ok(out.join(","))
}

/// URLs of any scheme with a host (`https://…`, `s3://bucket/…`,
/// `postgres://host:port/db`): the sources federation may read.
fn source_list(v: &str) -> Result<String> {
    let v = list(v.trim().trim_matches('\''))?;
    for u in v.split(',').filter(|u| !u.is_empty()) {
        let host = u
            .split_once("://")
            .map(|(scheme, rest)| (scheme, rest.split(['/', '?', '#']).next().unwrap_or("")));
        match host {
            Some((scheme, host))
                if !host.is_empty()
                    && !scheme.is_empty()
                    && scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) => {}
            _ => {
                return Err(Error::invalid_parameter(format!(
                    "{u} is not a URL with a scheme and a host"
                )));
            }
        }
    }
    Ok(v)
}

fn memory_text(v: &str) -> Result<String> {
    memory(v)?;
    Ok(v.trim().trim_matches('\'').to_string())
}

/// A memory size: a number of kB (as PostgreSQL's `work_mem`), or with a
/// unit (`kB`, `MB`, `GB`, `TB`; `B`).  At least 64 kB.
pub fn memory(v: &str) -> Result<usize> {
    let v = v.trim().trim_matches('\'');
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (n, unit) = (&v[..split], v[split..].trim());
    let n: u64 = n
        .parse()
        .map_err(|_| Error::invalid_parameter(format!("invalid memory size: \"{v}\"")))?;
    let scale: u64 = match unit {
        "" | "kB" => 1 << 10,
        "B" => 1,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => {
            return Err(Error::invalid_parameter(format!(
                "invalid memory size: \"{v}\" (valid units are B, kB, MB, GB and TB)"
            )));
        }
    };
    let bytes = n.saturating_mul(scale);
    if bytes < 64 << 10 {
        return Err(Error::invalid_parameter(format!(
            "{v} is below the minimum of 64kB"
        )));
    }
    Ok(usize::try_from(bytes).unwrap_or(usize::MAX))
}

fn duration_text(v: &str) -> Result<String> {
    duration(v)?;
    Ok(v.trim().to_string())
}

fn lifetime(v: &str) -> Result<String> {
    if v.trim().eq_ignore_ascii_case("infinity") {
        return Ok("infinity".into());
    }
    duration_text(v)
}

/// The setting that limits every routine's reach.
pub const ROUTINE_REACH: &str = "routine_reach";

/// The setting that says how long schedules' runs are kept.
pub const SCHEDULE_HISTORY: &str = "schedule_history";

/// The settings, and their defaults.
pub const KNOWN: &[Known] = &[
    Known {
        name: "work_mem",
        default: "64MB",
        description: "the memory each sort, hash table and materialised result of a statement holds before the rest goes to scratch space",
        check: memory_text,
    },
    Known {
        name: "batch_size",
        default: "1024",
        description: "the rows a vectorized operator works on at a time (0: one row at a time — vectorized execution off)",
        check: batch_text,
    },
    Known {
        name: "parallel_workers",
        default: "0",
        description: "the threads a statement's large scans and aggregates may use (0: as many as the database's CPUs; 1: none besides its own)",
        check: workers_text,
    },
    Known {
        name: "password_min_length",
        default: "1",
        description: "the fewest characters a password set by CREATE / ALTER ROLE may have",
        check: positive,
    },
    Known {
        name: "password_lifetime",
        default: "infinity",
        description: "how long a password set without VALID UNTIL works (an interval)",
        check: lifetime,
    },
    Known {
        name: "statement_timeout",
        default: "0",
        description: "the longest a statement may run (0: no limit); SET statement_timeout overrides",
        check: duration_text,
    },
    Known {
        name: crate::sync::rounds::SETTING,
        default: "auto",
        description: "how SYNC finds what changed for a device: auto, from the rows written where they are known, else by comparing the shape whole; whole, always so; SET sync_changes overrides",
        check: crate::sync::rounds::choice,
    },
    Known {
        name: "audit_statements",
        default: "none",
        description: "all: every statement is recorded in the audit log; none: only logins and DDL",
        check: none_or_all,
    },
    Known {
        name: "audit_retention",
        default: "30 days",
        description: "how long the audit log keeps a record (an interval; infinity: for ever); the server removes older ones, recording that it did",
        check: lifetime,
    },
    Known {
        name: "audit_roles",
        default: "",
        description: "the statements of these roles (and their members) are recorded, a comma-separated list",
        check: list,
    },
    Known {
        name: "monitor_roles",
        default: "",
        description: "these roles (and their members) see every session and its statement in nc_catalog.sessions, a comma-separated list",
        check: list,
    },
    Known {
        name: "audit_tables",
        default: "",
        description: "the statements that touch these tables are recorded, a comma-separated list",
        check: list,
    },
    Known {
        name: "audit_sources",
        default: "",
        description: "the statements that read foreign data under these places (files' directories, URLs: prefixes, comma-separated) are recorded",
        check: list,
    },
    Known {
        name: "foreign_secrets",
        default: "",
        description: "secrets for places of foreign data, 'prefix = secret, …': a read under a prefix (the longest) that names no secret takes its secret, when the reader may use it",
        check: secret_scopes,
    },
    Known {
        name: "model_urls",
        default: "",
        description: "the URLs (prefixes, comma-separated) a model made by a role other than an administrator may call beside its provider's own",
        check: url_list,
    },
    Known {
        name: "external_roots",
        default: "",
        description: "the directories (comma-separated) whose files a role other than an administrator may read as foreign tables or by name",
        check: list,
    },
    Known {
        name: "external_urls",
        default: "",
        description: "the URLs (prefixes, comma-separated) a role other than an administrator may read as foreign tables or by name",
        check: source_list,
    },
    Known {
        name: crate::foreign::LEAST,
        default: "any",
        description: "the least a link to another system may be: any (what its server's options say), encrypted, or verified (its certificate checked or pinned); this machine's own aside; the server's, and a database's own where it is stricter",
        check: crate::foreign::check_least,
    },
    Known {
        name: ROUTINE_REACH,
        default: "remote",
        description: "how far stored functions and procedures may read, whatever their own REACH: database (this one), server (another database of the server too), remote (foreign tables, attached servers and files too)",
        check: reach,
    },
    Known {
        name: crate::beside_write::SETTING,
        default: "one",
        description: "how far a transaction may write: none (its own database alone), one (one database, which may be another of the server) or several (in all it wrote in or in none); the server's, and a database's own where it is narrower",
        check: crate::beside_write::check,
    },
    Known {
        name: SCHEDULE_HISTORY,
        default: "30 days",
        description: "how long nc_catalog.schedule_runs keeps a run (an interval; infinity: by number alone, a schedule's last 10000)",
        check: lifetime,
    },
    Known {
        name: crate::databases::NEW_ACCESS,
        default: "closed",
        description: "who may enter a database made from now on: closed (its owner and the administrators, until GRANT CONNECT) or open (every role)",
        check: closed_or_open,
    },
    Known {
        name: crate::superusers::SETTING,
        default: "any",
        description: "where administrators log in from: local (this machine), networks besides (local, 10.0.5.0/24), or any",
        check: crate::superusers::check,
    },
    Known {
        name: SHOW_RELEASE,
        default: "off",
        description: "on: the server tells its release to who asks what it is before a login (nucleus identify); off: that it is nucleus, its protocol's versions and whether it speaks TLS alone",
        check: on_or_off,
    },
    Known {
        name: "login_lock_failures",
        default: "10",
        description: "failed logins in a row after which a role is locked for login_lock_time",
        check: positive,
    },
    Known {
        name: "login_lock_time",
        default: "15 minutes",
        description: "how long a role stays locked after too many failed logins",
        check: duration_text,
    },
];

/// The settings that say what a database reaches outside it, and what is
/// recorded of it: not its owner's to change.
const AN_ADMINISTRATORS: [&str; 13] = [
    "audit_statements",
    "audit_retention",
    "audit_roles",
    "audit_tables",
    "audit_sources",
    "monitor_roles",
    "foreign_secrets",
    "model_urls",
    "external_roots",
    "external_urls",
    crate::foreign::LEAST,
    ROUTINE_REACH,
    crate::beside_write::SETTING,
];

/// The settings about roles and logins, which the main database keeps for
/// the server.
const OF_THE_SERVER: [&str; 7] = [
    SHOW_RELEASE,
    crate::superusers::SETTING,
    "password_min_length",
    "password_lifetime",
    "login_lock_failures",
    "login_lock_time",
    crate::databases::NEW_ACCESS,
];

/// Whether a server tells its release before a login.
pub const SHOW_RELEASE: &str = "show_release";

fn on_or_off(v: &str) -> Result<String> {
    match v.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok("on".into()),
        "off" | "false" | "no" | "0" => Ok("off".into()),
        _ => Err(Error::invalid_parameter("on or off")),
    }
}

fn closed_or_open(v: &str) -> Result<String> {
    match v.to_ascii_lowercase().as_str() {
        v @ ("closed" | "open") => Ok(v.to_string()),
        _ => Err(Error::invalid_parameter("closed or open")),
    }
}

fn known(name: &str) -> Result<&'static Known> {
    KNOWN.iter().find(|k| k.name == name).ok_or_else(|| {
        Error::undefined_object(format!(
            "unrecognized database setting \"{name}\" (there are: {})",
            KNOWN.iter().map(|k| k.name).collect::<Vec<_>>().join(", ")
        ))
    })
}

fn key(name: &str) -> Vec<u8> {
    let mut k = SETTINGS.to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

/// A setting's value (its default when not set).
pub fn get(txn: &dyn KvTxn, name: &str) -> Result<String> {
    let k = known(name)?;
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Setting, name, || {
        Ok(match txn.get(&key(name))? {
            Some(v) => String::from_utf8_lossy(&v).into_owned(),
            None => k.default.to_string(),
        })
    })
}

/// A setting's value where it was set.
pub(crate) fn set_to(txn: &dyn KvTxn, name: &str) -> Result<Option<String>> {
    Ok(txn
        .get(&key(known(name)?.name))?
        .map(|v| String::from_utf8_lossy(&v).into_owned()))
}

/// Every setting: name, value, whether set, default, description.
pub fn all(txn: &dyn KvTxn) -> Result<Vec<(&'static Known, String, bool)>> {
    KNOWN
        .iter()
        .map(|k| {
            let set = txn.get(&key(k.name))?;
            Ok((
                k,
                set.as_ref().map_or(k.default.to_string(), |v| {
                    String::from_utf8_lossy(v).into_owned()
                }),
                set.is_some(),
            ))
        })
        .collect()
}

/// `ALTER DATABASE … SET name = value` (`None`: `RESET`).
pub fn set(txn: &mut dyn KvTxn, database: &str, name: &str, value: Option<&str>) -> Result<()> {
    let here = crate::databases::here(&*txn)?;
    let owns = here == database
        && crate::privileges::Checker::new().owns(
            &*txn,
            crate::privileges::Kind::Database,
            database,
        )?;
    if !owns {
        crate::access::require_superuser("ALTER DATABASE … SET")?;
    }
    if database != here {
        return Err(crate::databases::missing(database));
    }
    let k = known(name)?;
    if AN_ADMINISTRATORS.contains(&name) {
        crate::access::require_superuser(&format!("setting \"{name}\""))?;
    }
    if here != crate::privileges::DATABASE && OF_THE_SERVER.contains(&name) {
        return Err(Error::invalid_parameter(format!(
            "\"{name}\" is the server's, not a database's: set it on \"{}\"",
            crate::privileges::DATABASE
        )));
    }
    match value {
        Some(v) => {
            let v = (k.check)(v).map_err(|e| {
                Error::invalid_parameter(format!("invalid value for \"{name}\": {}", e.message))
            })?;
            if name == crate::superusers::SETTING {
                crate::superusers::may_set(&v)?;
            }
            txn.put(&key(name), v.as_bytes())?;
        }
        None => txn.delete(&key(name))?,
    }
    Ok(())
}

/// A duration: whole milliseconds (`5000`), a number and a unit (`5s`,
/// `100ms`, `2min`, `1h`, `1d`), or an interval (`'5 seconds'`); in µs.
pub fn duration(v: &str) -> Result<i64> {
    let v = v.trim().trim_matches('\'');
    if let Ok(ms) = v.parse::<i64>() {
        return if ms < 0 {
            Err(Error::invalid_parameter("a duration cannot be negative"))
        } else {
            Ok(ms * 1000)
        };
    }
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (n, unit) = (&v[..split], v[split..].trim());
    if let Ok(n) = n.parse::<i64>() {
        let scale = match unit {
            "us" => Some(1),
            "ms" => Some(1_000),
            "s" => Some(1_000_000),
            "min" => Some(60_000_000),
            "h" => Some(3_600_000_000),
            "d" => Some(86_400_000_000),
            _ => None,
        };
        if let Some(s) = scale {
            return Ok(n * s);
        }
    }
    let iv = crate::datetime::parse_interval(v)?;
    let us = (i64::from(iv.months) * 30 + i64::from(iv.days)) * 86_400_000_000 + iv.micros;
    if us < 0 {
        return Err(Error::invalid_parameter("a duration cannot be negative"));
    }
    Ok(us)
}
