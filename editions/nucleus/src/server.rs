// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus server`: the front ends a command line names — the nucleus
//! protocol by default, PostgreSQL compatibility (the `pg-compat` module,
//! which this edition includes) and MongoDB's (`mongo-compat`) on request,
//! the sample protocol adapter (`--front-end ndjson`, newline-delimited
//! JSON onto streams), and the nucleus protocol over WebSocket and HTTP
//! (`--web`, the `web` module; MCP over HTTP at its `/mcp`), gRPC (`--grpc`, the `grpc` module); TLS
//! (the `tls` module) for clients that ask, given a
//! certificate and its key.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Kv, Options};
use nucleus_server::{
    Config, DEFAULT_PASSWORD, DEFAULT_USER, FrontEnds, Password, Trust, serve_front_end,
};

/// Where in a server's directory its node of the cluster's ranges lives
/// (PLAN.md §M20).
pub const NODE_DIR: &str = "cluster-node";

pub fn run(args: &[String]) -> Result<(), String> {
    let Some(dir) = args.first() else {
        return Err("server: missing <dir>".into());
    };
    // The log file first, so what goes wrong next is in it; the last one
    // given (the command line's after the settings file's).
    if let Some(f) = args
        .windows(2)
        .rev()
        .find(|w| w[0] == "--log-file")
        .map(|w| &w[1])
    {
        nucleus_platform::log_to_file(Path::new(f)).map_err(|e| format!("--log-file {f}: {e}"))?;
    }
    let mut fronts = FrontEnds::builtin();
    fronts.add(Arc::new(nucleus_pg_compat::Pg))?;
    fronts.add(Arc::new(nucleus_mongo_compat::Mongo))?;
    fronts.add(Arc::new(nucleus_ndjson::Ndjson))?;
    fronts.add(Arc::new(nucleus_console::Console::new()))?;
    fronts.add(Arc::new(nucleus_grpc::Grpc::default()))?;
    // MCP over HTTP on the web front end (`/mcp`): read-only tools unless
    // the flags offer more.
    let mut mcp_options = nucleus_mcp::Options::default();
    let mut mcp_origins = Vec::new();
    // (front end, address): ncp always, on `--listen`'s address.
    let mut listen: Option<String> = None;
    let mut extra: Vec<(String, Option<String>)> = Vec::new();
    // NUCLEUS_PASSWORD: --password's default (a container's settings come
    // as its environment).
    let mut schedules = true;
    // Where administrators log in from: the setting `superuser_from`, set
    // as it starts (a container's, whose host is not local to it).
    let mut superuser_from = std::env::var("NUCLEUS_SUPERUSER_FROM")
        .ok()
        .filter(|v| !v.is_empty());
    let mut password = Some(
        std::env::var("NUCLEUS_PASSWORD")
            .ok()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| DEFAULT_PASSWORD.to_string()),
    );
    let mut user = DEFAULT_USER.to_string();
    let mut log_queries = false;
    let mut insecure = false;
    let mut announce = false;
    let mut confidential = false;
    let mut upgrade = nucleus_kv::UpgradeOptions::default();
    let (mut tls_cert, mut tls_key, mut tls_client_ca) = (None, None, None::<String>);
    let (mut oidc_issuer, mut oidc_audience, mut oidc_jwks) = (None, None, None::<String>);
    let (mut oidc_user_claim, mut oidc_role_claim) = (None::<String>, None::<String>);
    let mut ldap: std::collections::BTreeMap<&str, String> = Default::default();
    let mut trusted_proxies = Vec::new();
    let mut max_connections = None;
    let mut login_timeout = Some(nucleus_server::deadline::LOGIN_TIMEOUT);
    let mut client_check = Some(nucleus_server::gone::CLIENT_CHECK);
    let mut sync = nucleus_kv::SyncPolicy::default();
    let mut wal_minimal = true;
    let mut cache_bytes = None;
    let mut history_time = std::time::Duration::ZERO;
    let mut ranges = false;
    let mut range_sizes = nucleus_range::Sizes::DEFAULT;
    let mut range_check = std::time::Duration::from_secs(10);
    let mut range_load = nucleus_range::LoadRules::DEFAULT;
    let mut secrets_key = None::<String>;
    let mut subject_keys = None::<String>;
    let mut key_options = crate::keys::KeyOptions::default();
    let mut metrics = None::<String>;
    let mut socket = None::<String>;
    let mut otlp = None::<String>;
    let mut backup_key = None::<String>;
    let mut backup_to = None::<String>;
    let mut backup_every = None::<std::time::Duration>;
    let mut backup_full_every = 7u64;
    let mut backup_keep = None::<u64>;
    let mut restore_test_every = None::<std::time::Duration>;
    let mut restore_test_dir = None::<String>;
    // Replication (PLAN.md §M17.5): serving replicas, or being one.
    let mut replication = false;
    let mut replica_of = None::<String>;
    let mut replica_slot = "replica".to_string();
    let mut sync_replicas = 0usize;
    let mut max_slot_log: Option<u64> = None;
    let mut replication_timeout = nucleus_server::replication::DEFAULT_TIMEOUT;
    let mut peer_tls_ca: Option<String> = None;
    // A cluster (§M17.5 R4c): its other members, this one's name, the
    // lease; a witness holds no data of its own.
    let mut cluster = None::<String>;
    let mut member = None::<String>;
    let mut lease = std::time::Duration::from_secs(5);
    let mut witness = false;
    let mut rejoin = false;
    // A node of the cluster's ranges (§M20): the nodes to join by, where
    // it stands, where others reach it.
    let mut join = Vec::<String>::new();
    let mut locality = String::new();
    let mut advertise = None::<String>;
    let mut node_dead_after = None::<u64>;
    let mut node_history = None::<u64>;
    let mut cluster_sql = None::<String>;
    let mut replica_user = None;
    let mut replica_password = std::env::var("NUCLEUS_REPLICA_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty());
    let mut rest = args[1..].iter().peekable();
    // An optional address after a flag.
    let addr = |rest: &mut std::iter::Peekable<std::slice::Iter<'_, String>>| match rest.peek() {
        Some(next) if !next.starts_with("--") => rest.next().cloned(),
        _ => None,
    };
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--listen" => listen = Some(rest.next().ok_or("--listen needs an address")?.clone()),
            "--socket" => socket = Some(rest.next().ok_or("--socket needs a path")?.clone()),
            "--pg-compat" => extra.push(("pg".into(), addr(&mut rest))),
            "--mongo-compat" => extra.push(("mongo".into(), addr(&mut rest))),
            "--console" => extra.push(("console".into(), addr(&mut rest))),
            "--web" => extra.push(("web".into(), addr(&mut rest))),
            "--grpc" => extra.push(("grpc".into(), addr(&mut rest))),
            "--mcp-allow-writes" => mcp_options.allow_writes = true,
            "--mcp-memory" => mcp_options.memory = true,
            "--mcp-allow-erasure" => mcp_options.erasure = true,
            "--mcp-origin" => {
                mcp_origins.push(rest.next().ok_or("--mcp-origin needs an origin")?.clone())
            }
            "--otlp" => otlp = Some(rest.next().ok_or("--otlp needs an endpoint")?.clone()),
            "--metrics" => {
                metrics =
                    Some(addr(&mut rest).unwrap_or_else(|| nucleus_prometheus::DEFAULT_ADDR.into()))
            }
            "--front-end" => {
                let name = rest.next().ok_or("--front-end needs a name")?.clone();
                extra.push((name, addr(&mut rest)));
            }
            "--user" => user = rest.next().ok_or("--user needs a name")?.clone(),
            "--password" => password = Some(rest.next().ok_or("--password needs a value")?.clone()),
            "--no-auth" => password = None,
            "--no-schedules" => schedules = false,
            "--no-database-metrics" => nucleus_sql::per_database::show(false),
            "--superuser-from" => {
                superuser_from = Some(rest.next().ok_or("--superuser-from needs a value")?.clone());
            }
            "--sync" => {
                sync = match rest.next().map(String::as_str) {
                    Some("ordered") => nucleus_kv::SyncPolicy::Ordered,
                    Some("full") => nucleus_kv::SyncPolicy::Full,
                    _ => return Err("--sync takes ordered or full".into()),
                }
            }
            "--wal" => {
                wal_minimal = match rest.next().map(String::as_str) {
                    Some("minimal") => true,
                    Some("full") => false,
                    _ => return Err("--wal takes minimal or full".into()),
                }
            }
            "--cache" => {
                let v = rest.next().ok_or("--cache needs a size")?;
                cache_bytes = Some(nucleus_sql::dbsettings::memory(v).map_err(|e| e.message)?);
            }
            "--ranges" => ranges = true,
            "--range-split" => {
                let v = rest.next().ok_or("--range-split needs a size")?;
                let n = nucleus_sql::dbsettings::memory(v).map_err(|e| e.message)?;
                if n == 0 {
                    return Err(format!("--range-split {v}: above 0"));
                }
                range_sizes = nucleus_range::Sizes::split_past(n as u64);
            }
            "--range-load" => {
                let v = rest.next().ok_or("--range-load needs requests a second")?;
                range_load.per_second = v
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| format!("--range-load {v}: requests a second, 0 for none"))?;
            }
            "--range-check" => {
                let v = rest.next().ok_or("--range-check needs a duration")?;
                let us = nucleus_sql::dbsettings::duration(v).map_err(|e| e.message)?;
                if us <= 0 {
                    return Err(format!("--range-check {v}: above 0"));
                }
                range_check = std::time::Duration::from_micros(us as u64);
            }
            "--history" => {
                let v = rest.next().ok_or("--history needs a duration")?;
                let us = nucleus_sql::dbsettings::duration(v).map_err(|e| e.message)?;
                history_time = std::time::Duration::from_micros(us as u64);
            }
            "--index-cache" => {
                let v = rest.next().ok_or("--index-cache needs a size")?;
                nucleus_sql::set_index_cache(
                    nucleus_sql::dbsettings::memory(v).map_err(|e| e.message)?,
                );
            }
            "--log-queries" => log_queries = true,
            k if key_options.take(k, &mut rest)? => {}
            "--secrets-key" => {
                secrets_key = Some(rest.next().ok_or("--secrets-key needs a file")?.clone())
            }
            "--subject-keys" => {
                subject_keys = Some(rest.next().ok_or("--subject-keys needs a file")?.clone())
            }
            "--backup-key" => {
                backup_key = Some(rest.next().ok_or("--backup-key needs a file")?.clone())
            }
            "--backup-to" => {
                backup_to = Some(rest.next().ok_or("--backup-to needs a repository")?.clone())
            }
            "--backup-every" => {
                let v = rest.next().ok_or("--backup-every needs a duration")?;
                let us = nucleus_sql::dbsettings::duration(v).map_err(|e| e.message)?;
                if us < 1_000_000 {
                    return Err(format!("--backup-every {v}: at least a second"));
                }
                backup_every = Some(std::time::Duration::from_micros(us as u64));
            }
            "--backup-full-every" => {
                let n = rest.next().ok_or("--backup-full-every needs a number")?;
                backup_full_every = n
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("--backup-full-every {n}: a number above 0"))?;
            }
            "--restore-test-every" => {
                let v = rest.next().ok_or("--restore-test-every needs a duration")?;
                let us = nucleus_sql::dbsettings::duration(v).map_err(|e| e.message)?;
                if us < 1_000_000 {
                    return Err(format!("--restore-test-every {v}: at least a second"));
                }
                restore_test_every = Some(std::time::Duration::from_micros(us as u64));
            }
            "--restore-test-dir" => {
                restore_test_dir = Some(
                    rest.next()
                        .ok_or("--restore-test-dir needs a directory")?
                        .clone(),
                )
            }
            "--backup-keep" => {
                let n = rest.next().ok_or("--backup-keep needs a number")?;
                backup_keep = Some(
                    n.parse()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("--backup-keep {n}: a number above 0"))?,
                );
            }
            f @ ("--upgrade" | "--upgrade-backup" | "--upgrade-backup-keep") => {
                let v = rest.next().ok_or_else(|| format!("{f} needs a value"))?;
                upgrade.set(&f[2..], v)?;
            }
            "--insecure" => insecure = true,
            "--announce" => announce = true,
            "--confidential" => confidential = true,
            // Under a service manager (PLAN.md §M14.35): read by
            // `supervise::serve` before this.
            "--service" => {}
            // Taken before the rest (below).
            "--log-file" => {
                rest.next().ok_or("--log-file needs a file")?;
            }
            "--replication" => replication = true,
            "--cluster" => {
                cluster = Some(
                    rest.next()
                        .ok_or("--cluster needs name@host:port,…")?
                        .clone(),
                )
            }
            "--member" => member = Some(rest.next().ok_or("--member needs a name")?.clone()),
            "--lease" => {
                let ms = rest.next().ok_or("--lease needs milliseconds")?;
                lease = std::time::Duration::from_millis(
                    ms.parse()
                        .ok()
                        .filter(|&n: &u64| n >= 100)
                        .ok_or_else(|| format!("--lease {ms}: milliseconds, at least 100"))?,
                );
            }
            "--witness" => witness = true,
            "--join" => {
                join.extend(
                    rest.next()
                        .ok_or("--join needs host:port,…")?
                        .split(',')
                        .filter(|a| !a.is_empty())
                        .map(str::to_string),
                );
            }
            "--locality" => {
                locality = rest
                    .next()
                    .ok_or("--locality needs region=…,zone=…")?
                    .clone()
            }
            "--advertise" => {
                advertise = Some(rest.next().ok_or("--advertise needs host:port")?.clone())
            }
            "--node-dead-after" => {
                let s = rest.next().ok_or("--node-dead-after needs seconds")?;
                node_dead_after = Some(
                    s.parse()
                        .ok()
                        .filter(|&n: &u64| n >= 1)
                        .ok_or_else(|| format!("--node-dead-after {s}: seconds, at least 1"))?,
                );
            }
            "--node-history" => {
                let s = rest.next().ok_or("--node-history needs seconds")?;
                node_history = Some(
                    s.parse()
                        .ok()
                        .filter(|&n: &u64| n >= 10)
                        .ok_or_else(|| format!("--node-history {s}: seconds, at least 10"))?,
                );
            }
            "--cluster-sql" => {
                cluster_sql = Some(rest.next().ok_or("--cluster-sql needs host:port")?.clone())
            }
            "--rejoin" => rejoin = true,
            "--sync-replicas" => {
                let n = rest.next().ok_or("--sync-replicas needs a number")?;
                sync_replicas = n
                    .parse()
                    .map_err(|_| format!("--sync-replicas {n}: a number"))?;
                replication |= sync_replicas > 0;
            }
            "--replication-timeout" => {
                let n = rest.next().ok_or("--replication-timeout needs seconds")?;
                replication_timeout = std::time::Duration::from_secs(
                    n.parse::<u64>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| format!("--replication-timeout {n}: seconds, above 0"))?,
                );
            }
            "--peer-tls-ca" => {
                peer_tls_ca = Some(rest.next().ok_or("--peer-tls-ca needs a file")?.clone())
            }
            "--max-slot-log" => {
                let n = rest.next().ok_or("--max-slot-log needs MiB")?;
                max_slot_log = Some(
                    n.parse::<u64>()
                        .ok()
                        .filter(|&n| n > 0)
                        .and_then(|n| n.checked_mul(1 << 20))
                        .ok_or_else(|| format!("--max-slot-log {n}: MiB, above 0"))?,
                );
            }
            "--replica-of" => {
                replica_of = Some(rest.next().ok_or("--replica-of needs host:port")?.clone());
                // Its log whole and its replication side ready, so that
                // once promoted it serves replicas (§M17.5 R4).
                replication = true;
            }
            "--replica-slot" => {
                replica_slot = rest.next().ok_or("--replica-slot needs a name")?.clone()
            }
            "--replica-user" => {
                replica_user = Some(rest.next().ok_or("--replica-user needs a name")?.clone())
            }
            "--replica-password" => {
                replica_password = Some(
                    rest.next()
                        .ok_or("--replica-password needs a value")?
                        .clone(),
                )
            }
            "--tls-cert" => tls_cert = Some(rest.next().ok_or("--tls-cert needs a file")?.clone()),
            "--tls-key" => tls_key = Some(rest.next().ok_or("--tls-key needs a file")?.clone()),
            "--oidc-issuer" => {
                oidc_issuer = Some(rest.next().ok_or("--oidc-issuer needs a URL")?.clone())
            }
            "--oidc-audience" => {
                oidc_audience = Some(rest.next().ok_or("--oidc-audience needs a name")?.clone())
            }
            "--oidc-jwks" => {
                oidc_jwks = Some(rest.next().ok_or("--oidc-jwks needs a file")?.clone())
            }
            "--oidc-user-claim" => {
                oidc_user_claim = Some(
                    rest.next()
                        .ok_or("--oidc-user-claim needs a claim")?
                        .clone(),
                )
            }
            "--oidc-role-claim" => {
                oidc_role_claim = Some(
                    rest.next()
                        .ok_or("--oidc-role-claim needs a claim")?
                        .clone(),
                )
            }
            "--ldap-url"
            | "--ldap-bind-dn"
            | "--ldap-search-base"
            | "--ldap-search-attribute"
            | "--ldap-search-dn"
            | "--ldap-search-password"
            | "--ldap-ca" => {
                let v = rest
                    .next()
                    .ok_or_else(|| format!("{a} needs a value"))?
                    .clone();
                ldap.insert(&a[7..], v);
            }
            "--max-connections" => {
                let n = rest.next().ok_or("--max-connections needs a number")?;
                max_connections = Some(
                    n.parse()
                        .map_err(|_| format!("--max-connections {n}: not a number"))?,
                );
            }
            "--login-timeout" => {
                let n = rest.next().ok_or("--login-timeout needs seconds")?;
                let s: u64 = n
                    .parse()
                    .map_err(|_| format!("--login-timeout {n}: not a number of seconds"))?;
                login_timeout = (s > 0).then(|| std::time::Duration::from_secs(s));
            }
            "--client-check" => {
                let n = rest.next().ok_or("--client-check needs seconds")?;
                let s: u64 = n
                    .parse()
                    .map_err(|_| format!("--client-check {n}: not a number of seconds"))?;
                client_check = (s > 0).then(|| std::time::Duration::from_secs(s));
            }
            "--trusted-proxy" => {
                let cidr = rest
                    .next()
                    .ok_or("--trusted-proxy needs an address (CIDR)")?;
                nucleus_sql::inet::parse_cidr(cidr)
                    .map_err(|e| format!("--trusted-proxy {cidr}: {}", e.message))?;
                trusted_proxies.push(cidr.clone());
            }
            "--ldap-starttls" => {
                ldap.insert("starttls", String::new());
            }
            "--tls-client-ca" => {
                tls_client_ca = Some(rest.next().ok_or("--tls-client-ca needs a file")?.clone())
            }
            other => return Err(format!("server: unknown option {other}")),
        }
    }
    // Inside an attested TEE (PLAN.md §M26 A2e): the root released by
    // attestation, connections over TLS terminated here, authentication.
    if confidential {
        if insecure {
            return Err("server: --confidential and --insecure do not go together".into());
        }
        if password.is_none() {
            return Err("server: --confidential and --no-auth do not go together".into());
        }
        if tls_cert.is_none() || tls_key.is_none() {
            return Err("server: --confidential needs --tls-cert and --tls-key (TLS terminated inside the TEE)".into());
        }
        key_options
            .confidential(nucleus_confidential::confidential)
            .map_err(|e| format!("server: --confidential: {e}"))?;
        nucleus_platform::log!(
            "nucleus: confidential: the root released to this TEE by attestation"
        );
    }
    let schedule = match (backup_to, backup_every) {
        (Some(to), Some(every)) => {
            // A path made absolute (BACKUP TO's: on the server).
            let to = if to.contains("://") {
                to
            } else {
                std::path::absolute(&to)
                    .map_err(|e| format!("--backup-to {to}: {e}"))?
                    .to_string_lossy()
                    .into_owned()
            };
            Some(nucleus_server::backups::Schedule {
                to,
                every,
                full_every: backup_full_every,
                keep: backup_keep,
            })
        }
        (None, None) if backup_keep.is_none() => None,
        _ => return Err("server: --backup-to and --backup-every go together".into()),
    };
    let restore_tests = match (&schedule, restore_test_every) {
        (Some(s), Some(every)) => {
            let scratch = restore_test_dir.map_or_else(
                || format!("{dir}.restore-test").into(),
                std::path::PathBuf::from,
            );
            nucleus_server::backups::claim_scratch(&scratch)
                .map_err(|e| format!("server: --restore-test-dir: {e}"))?;
            Some(nucleus_server::backups::RestoreTests {
                to: s.to.clone(),
                every,
                scratch,
            })
        }
        (None, Some(_)) => {
            return Err(
                "server: --restore-test-every tests --backup-to's backups: give both".into(),
            );
        }
        (_, None) if restore_test_dir.is_some() => {
            return Err("server: --restore-test-dir goes with --restore-test-every".into());
        }
        (_, None) => None,
    };
    let backup_key_id = nucleus_server::backups::load_key(backup_key.as_deref())?;
    let weak_password = password.as_deref() == Some(DEFAULT_PASSWORD);
    let no_auth = password.is_none();
    let shown_user = user.clone();
    // The members' connections to each other over TLS (§M17.5 R6c): their
    // certificates checked against --peer-tls-ca; this server's own
    // certificate shown as the client's, for servers asking for one.
    let peer_tls: Option<Arc<dyn nucleus_client::Tls>> = match &peer_tls_ca {
        None => None,
        Some(ca) => {
            let t = nucleus_tls::ClientTls::with_ca_file(ca.as_ref())
                .map_err(|e| format!("server: --peer-tls-ca: {e}"))?;
            let t = match (&tls_cert, &tls_key) {
                (Some(cert), Some(key)) => t
                    .with_client_certificate_files(cert.as_ref(), key.as_ref())
                    .map_err(|e| format!("server: --peer-tls-ca with --tls-cert: {e}"))?,
                _ => t,
            };
            let t = t
                .latest_only()
                .map_err(|e| format!("server: --peer-tls-ca: {e}"))?;
            Some(Arc::new(t))
        }
    };
    // Servers of one system are started alike: the login of this one is
    // the others' too, unless told.
    let replica_user = replica_user.unwrap_or_else(|| user.clone());
    let replica_password = replica_password
        .or_else(|| password.clone())
        .or_else(|| Some(DEFAULT_PASSWORD.to_string()));
    // Between servers nothing goes in the clear beyond this machine
    // (§M30 A13), unless the owner says --insecure.
    let peer_strict = peer_tls.is_some() || !insecure;
    if peer_tls.is_none() {
        let members = cluster.iter().flat_map(|l| l.split(','));
        let far: Vec<&str> = members
            .map(|m| m.split_once('@').map_or(m, |(_, at)| at))
            .chain(replica_of.as_deref())
            .chain(join.iter().flat_map(|l| l.split(',')))
            .chain(advertise.as_deref())
            .filter(|at| !at.is_empty() && !on_this_machine(at))
            .collect();
        if !far.is_empty() {
            const OPEN: &str = "what goes between this server and those of its cluster, its \
                                primary or its replicas is not encrypted";
            if peer_strict {
                return Err(format!(
                    "server: {OPEN} ({}): give each --peer-tls-ca, --tls-cert and --tls-key — or \
                     say --insecure, where nobody else is on the network",
                    far.join(", ")
                ));
            }
            nucleus_platform::log!("nucleus: WARNING: {OPEN} (--insecure): {}", far.join(", "));
            nucleus_server::replication::in_the_clear();
        }
    }
    let config = Config {
        known_peers: peer_tls_ca.is_some() && tls_cert.is_some(),
        auth: match password {
            Some(password) => Arc::new(Password { user, password }),
            None => Arc::new(Trust),
        },
        log_queries,
        registry: crate::sql::registry(),
        tls: match (tls_cert, tls_key) {
            (Some(cert), Some(key)) => {
                let tls = nucleus_tls::ServerTls::from_pem_files(cert.as_ref(), key.as_ref())
                    .map_err(|e| format!("server: TLS: {e}"))?;
                let tls = match &tls_client_ca {
                    Some(ca) => tls
                        .accepting_client_certificates_file(ca.as_ref())
                        .map_err(|e| format!("server: --tls-client-ca: {e}"))?,
                    None => tls,
                };
                let tls = match &peer_tls_ca {
                    Some(ca) => tls
                        .accepting_peers_file(ca.as_ref())
                        .map_err(|e| format!("server: --peer-tls-ca: {e}"))?,
                    None => tls,
                };
                Some(Arc::new(tls))
            }
            (None, None) if tls_client_ca.is_some() => {
                return Err("server: --tls-client-ca needs --tls-cert and --tls-key".into());
            }
            (None, None) => None,
            _ => return Err("server: --tls-cert and --tls-key go together".into()),
        },
        bearer: match (oidc_issuer, oidc_audience) {
            (Some(issuer), Some(audience)) => {
                let keys = match &oidc_jwks {
                    Some(file) => nucleus_oidc::Keys::Static(
                        std::fs::read_to_string(file)
                            .map_err(|e| format!("--oidc-jwks {file}: {e}"))
                            .and_then(|t| nucleus_oidc::Jwks::from_json(&t))
                            .map_err(|e| format!("server: {e}"))?,
                    ),
                    None => nucleus_oidc::Keys::Discover,
                };
                let mut oidc = nucleus_oidc::Oidc::new(&issuer, &audience, keys);
                if let Some(c) = &oidc_user_claim {
                    oidc = oidc.user_claim(c);
                }
                if let Some(c) = &oidc_role_claim {
                    oidc = oidc.role_claim(c);
                }
                Some(Arc::new(oidc) as Arc<dyn nucleus_server::Bearer>)
            }
            (None, None) if oidc_jwks.is_none() => None,
            _ => return Err("server: --oidc-issuer and --oidc-audience go together".into()),
        },
        directory: match ldap.get("url") {
            None if ldap.is_empty() => None,
            None => return Err("server: the --ldap-* options need --ldap-url".into()),
            Some(url) => {
                let mut d = match (ldap.get("bind-dn"), ldap.get("search-base")) {
                    (Some(t), None) => nucleus_ldap::Ldap::bind(url, t),
                    (None, Some(base)) => nucleus_ldap::Ldap::search(
                        url,
                        base,
                        ldap.get("search-attribute").map_or("uid", String::as_str),
                    ),
                    _ => Err("give --ldap-bind-dn or --ldap-search-base".into()),
                }
                .map_err(|e| format!("server: LDAP: {e}"))?;
                if let (Some(dn), Some(pw)) = (ldap.get("search-dn"), ldap.get("search-password")) {
                    d = d.with_search_account(dn, pw);
                }
                if ldap.contains_key("starttls") {
                    d = d.starttls();
                }
                if let Some(ca) = ldap.get("ca") {
                    d = d
                        .with_ca_file(ca.as_ref())
                        .map_err(|e| format!("server: --ldap-ca: {e}"))?;
                }
                Some(Arc::new(d) as Arc<dyn nucleus_server::Directory>)
            }
        },
        trusted_proxies,
        max_connections,
        login_timeout,
        client_check,
        throttle: Default::default(),
        replication: None,
        cluster: None,
        replica: None,
        kvnode: None,
    };
    // A replaced primary's way back (§M17.5 R7): its directory set aside
    // once it exited so, then a replica of the cluster until promoted.
    let rejoining = if cluster.is_some() && rejoin && !witness {
        use nucleus_server::cluster::{Rejoin, rejoin_state, set_aside};
        let name = member
            .clone()
            .ok_or("--rejoin needs --member (the slot it follows in)")?;
        let mut state = rejoin_state(Path::new(dir)).map_err(|e| format!("{dir}: {e}"))?;
        if let Rejoin::SetAside(epoch) = state {
            let to = set_aside(Path::new(dir), epoch)
                .map_err(|e| format!("{dir}: setting it aside: {e}"))?;
            nucleus_platform::log!(
                "nucleus: cluster: replaced by epoch {epoch}: the database set aside in {} \
                 (what it committed after the fork is there only), {dir} seeded anew",
                to.display()
            );
            state = Rejoin::Follow;
        }
        if state == Rejoin::Follow && replica_of.is_none() {
            // Any member: one that is no primary sends it on (R4d).
            let first = cluster
                .iter()
                .flat_map(|l| l.split(','))
                .find_map(|m| m.split_once('@').map(|(_, at)| at.to_string()))
                .ok_or("--cluster names no member")?;
            replica_of = Some(first);
            replica_slot = name;
            replication = true;
        }
        state == Rejoin::Follow
    } else {
        false
    };
    let defaults = Options::default();
    // A database with slots keeps serving them (its replicas would lose
    // their place otherwise).
    if !replication && nucleus_server::replication::Primary::has_slots(Path::new(dir)) {
        nucleus_platform::log!(
            "nucleus: the database has replicas' slots ({}): serving replicas as --replication would",
            nucleus_server::replication::SLOTS_FILE
        );
        replication = true;
    }
    // A primary upgrades last (PLAN.md §M29 U4): while a replica of its
    // slots reads less than this build writes, its level is held.
    let below =
        nucleus_server::replication::Primary::replicas_below(Path::new(dir), upgrade.level());
    if !below.is_empty() {
        upgrade.held_by = Some(format!(
            "replicas read less than level {}: {} — upgrade them first, then restart this \
             primary",
            upgrade.level(),
            below
                .iter()
                .map(|(name, reads, release)| format!(
                    "{name} (level {reads}, nucleus {})",
                    nucleus_storage::compat::unpack(*release)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // `--upgrade hold` holds the cluster's level too (§M29 U5).
    let hold_level = !upgrade.finalize;
    let opts = Options {
        upgrade,
        sync,
        wal_minimal,
        replication,
        cache_bytes: cache_bytes.unwrap_or(defaults.cache_bytes),
        history_time,
        ..defaults
    };
    // The metrics and health checks (PLAN.md §M14.18) before the
    // database: a probe sees a long recovery as alive, not ready.  Every
    // layer's instruments there from the first scrape.
    nucleus_sql::metrics::register();
    let metrics_addr = match metrics {
        Some(addr) => {
            let l = crate::supervise::bind(&addr, " (metrics)")?;
            let a = l.local_addr().map_err(|e| e.to_string())?;
            if !a.ip().is_loopback() && config.tls.is_none() && !insecure {
                return Err(format!(
                    "server: refusing to serve metrics on {a} over plain HTTP: give --tls-cert and --tls-key, listen on loopback, or say --insecure"
                ));
            }
            let exporter = nucleus_prometheus::Prometheus::new(l, config.tls.clone());
            nucleus_platform::metrics::Exporter::start(
                Box::new(exporter),
                nucleus_platform::metrics::global(),
            )
            .map_err(|e| format!("metrics: {e}"))?;
            Some(a)
        }
        None => None,
    };
    // OpenTelemetry: pushed to a collector (--otlp or the SDKs' variables).
    let otlp = nucleus_otlp::Otlp::from_env(otlp)?;
    let otlp_shown = otlp
        .as_ref()
        .map(|o| format!("{} every {}s", o.endpoint, o.interval.as_secs_f64()));
    if let Some(o) = otlp {
        nucleus_platform::metrics::Exporter::start(
            Box::new(o),
            nucleus_platform::metrics::global(),
        )
        .map_err(|e| format!("otlp: {e}"))?;
    }
    // Under its data key when it is encrypted (PLAN.md §M14.30 K2e).
    let opening = std::time::Instant::now();
    let options = opts.clone();
    let db =
        crate::keys::open_database(dir, &key_options.settings(dir), opts).inspect_err(|e| {
            // Another server has the directory: a configuration error, not
            // one a restart mends (PLAN.md §M14.35).
            if e.contains("in use by another process") {
                crate::supervise::config_error();
            }
        })?;
    if db.replayed() > 0 {
        nucleus_platform::log!(
            "nucleus: recovered: {} batch(es) of the WAL replayed in {:.2} s (the last stop \
             took no checkpoint)",
            db.replayed(),
            opening.elapsed().as_secs_f64()
        );
    }
    // Promoted since it rejoined: a primary, as the command line says.
    if rejoining
        && !nucleus_server::replication::is_following(&db)?
        && !nucleus_server::replication::is_empty(&db)?
    {
        nucleus_server::cluster::mark_rejoin(Path::new(dir), nucleus_server::cluster::Rejoin::No)
            .map_err(|e| format!("{dir}: {e}"))?;
        replica_of = None;
    }
    // The other members of its cluster (§M17.5 R4c).
    let mut peers: Vec<(String, nucleus_client::Config)> = Vec::new();
    for m in cluster
        .iter()
        .flat_map(|l| l.split(','))
        .filter(|m| !m.is_empty())
    {
        let (name, at) = m
            .split_once('@')
            .ok_or_else(|| format!("--cluster {m}: not name@host:port"))?;
        let (host, port) = at
            .rsplit_once(':')
            .and_then(|(h, p)| Some((h.trim_matches(['[', ']']), p.parse().ok()?)))
            .ok_or_else(|| format!("--cluster {m}: not name@host:port"))?;
        peers.push((
            name.to_string(),
            nucleus_client::Config {
                host: host.to_string(),
                port,
                user: replica_user.clone(),
                password: replica_password.clone(),
                client_name: "nucleus cluster".into(),
                connect_timeout: lease / 2,
                read_timeout: Some(lease),
                tls: peer_tls.clone(),
                strict: peer_strict,
                ..Default::default()
            },
        ));
    }
    // A replica: seeded first when new (before anything else touches the
    // database), then following its primary (PLAN.md §M17.5) — or, in a
    // cluster, whichever member serves it (R4d).
    let replica = match &replica_of {
        None => None,
        Some(primary) => {
            let (host, port) = match primary.rsplit_once(':') {
                Some((h, p)) => (
                    h.trim_matches(['[', ']']).to_string(),
                    p.parse()
                        .map_err(|_| format!("--replica-of {primary}: not host:port"))?,
                ),
                None => (primary.clone(), nucleus_server::DEFAULT_PORT),
            };
            let alternates = peers
                .iter()
                .filter(|(_, c)| (c.host.as_str(), c.port) != (host.as_str(), port))
                .map(|(_, c)| nucleus_client::Config {
                    client_name: "nucleus replica".into(),
                    read_timeout: Some(replication_timeout),
                    ..c.clone()
                })
                .collect();
            let config = nucleus_server::replication::ReplicaConfig {
                primary: nucleus_client::Config {
                    host,
                    port,
                    user: replica_user.clone(),
                    password: replica_password.clone(),
                    client_name: "nucleus replica".into(),
                    read_timeout: Some(replication_timeout),
                    tls: peer_tls.clone(),
                    strict: peer_strict,
                    ..Default::default()
                },
                slot: replica_slot.clone(),
                alternates,
            };
            // In a cluster, seeded once following: the primary takes
            // writes — and serves seeds — only after a majority of the
            // members answered it, this one perhaps among them (R4d).
            let r = if peers.is_empty() {
                nucleus_server::replication::Replica::start(db.clone(), config)
            } else {
                nucleus_server::replication::Replica::open(db.clone(), config)
            }
            .map_err(|e| format!("replica of {primary}: {e}"))?;
            nucleus_platform::log!(
                "nucleus: a replica of {primary} (slot {replica_slot}), at commit {}",
                r.state().applied
            );
            Some(r)
        }
    };
    let primary = if replication {
        let p = nucleus_server::replication::Primary::open(db.clone(), Path::new(dir))
            .map_err(|e| format!("replication: {e}"))?;
        p.set_max_retained(max_slot_log);
        p.set_timeout(replication_timeout);
        if sync_replicas > 0 {
            p.set_sync_replicas(sync_replicas);
            eprintln!(
                "nucleus: synchronous replication: a commit waits for {sync_replicas} replica(s)"
            );
        }
        Some(p)
    } else {
        None
    };
    // A replica keeps its primary's other slots, so that promoted it
    // serves those replicas from where they are (§M17.5 R4b).
    if let (Some(r), Some(p)) = (&replica, &primary) {
        r.keep_slots(Arc::clone(p));
    }
    nucleus_server::replication::publish(primary.clone(), replica.clone());
    let member = match &cluster {
        None => None,
        Some(_) => {
            let peers = peers.clone();
            let name = member.clone().unwrap_or_else(|| {
                if replica.is_some() {
                    replica_slot.clone()
                } else {
                    "primary".into()
                }
            });
            let m = nucleus_server::cluster::Member::open(
                Path::new(dir),
                nucleus_server::cluster::ClusterConfig {
                    name: name.clone(),
                    peers,
                    lease,
                },
                (!witness).then(|| db.clone()),
            )
            .map_err(|e| format!("cluster: {e}"))?;
            m.attach(primary.clone(), replica.clone());
            nucleus_server::cluster::publish(Some(Arc::clone(&m)));
            nucleus_platform::log!(
                "nucleus: cluster member {name}{} (lease {} ms)",
                if witness { ", a witness" } else { "" },
                lease.as_millis()
            );
            let run = Arc::clone(&m);
            std::thread::Builder::new()
                .name("cluster".into())
                .spawn(move || run.run())
                .map_err(|e| e.to_string())?;
            let watched = Arc::clone(&m);
            let at = dir.to_string();
            std::thread::Builder::new()
                .name("cluster rejoin".into())
                .spawn(move || watch_replaced(&watched, &at, rejoin, lease))
                .map_err(|e| e.to_string())?;
            Some(m)
        }
    };
    if witness && member.is_none() {
        return Err("--witness needs --cluster".into());
    }
    if witness {
        // It holds no data: its sessions read only, and say so (a client
        // looking for the primary passes it by, §M17.5 R5).
        db.engine().set_replica(true);
    }
    // A node of the cluster's ranges (§M20): one made by `nucleus
    // cluster init`, one that ran here before, or — with --join — new.
    let node_dir = Path::new(dir).join(NODE_DIR);
    let kvnode = if !join.is_empty() || node_dir.join(nucleus_server::kvnode::NODE_FILE).exists() {
        let address = advertise
            .clone()
            .or_else(|| listen.clone())
            .unwrap_or_else(|| format!("127.0.0.1:{}", nucleus_server::DEFAULT_PORT));
        let peer = nucleus_client::Config {
            user: replica_user.clone(),
            password: replica_password.clone(),
            tls: peer_tls.clone(),
            strict: peer_strict,
            ..Default::default()
        };
        let mut c = nucleus_server::kvnode::KvConfig::new(node_dir, address.clone(), peer);
        c.locality = locality.clone();
        c.join = join.clone();
        c.hold = hold_level;
        if let Some(s) = node_dead_after {
            c.set_dead_after(std::time::Duration::from_secs(s));
        }
        if let Some(s) = node_history {
            c.history = std::time::Duration::from_secs(s);
        }
        let n = nucleus_server::kvnode::KvNode::start(c).map_err(|e| format!("cluster: {e}"))?;
        nucleus_platform::log!(
            "nucleus: node {} of the cluster's ranges, at {address}{}",
            n.id(),
            if join.is_empty() {
                String::new()
            } else {
                format!(", joining by {}", join.join(","))
            }
        );
        nucleus_server::kvnode::publish(Some(n.clone()));
        Some(n)
    } else if !locality.is_empty()
        || advertise.is_some()
        || node_dead_after.is_some()
        || node_history.is_some()
        || cluster_sql.is_some()
    {
        return Err(
            "--locality, --advertise, --node-dead-after, --node-history and --cluster-sql go \
             with --join (or after `nucleus cluster init`)"
                .into(),
        );
    } else {
        None
    };
    // SQL on the cluster's ranges (§M21 T7), on a port of its own: the
    // node's port keeps its logins on this server's own store, so the
    // nodes' traffic never waits for the cluster it carries.
    let cluster_sql = match (&cluster_sql, &kvnode) {
        (Some(addr), Some(n)) => {
            let l = crate::supervise::bind(addr, "")?;
            let ckv = nucleus_server::clusterkv::ClusterKv::new(Arc::clone(n))
                .map_err(|e| format!("cluster SQL: {e}"))?;
            nucleus_platform::log!("nucleus: SQL on the cluster's ranges at {addr}");
            Some((l, Arc::new(ckv) as Arc<dyn Kv>))
        }
        _ => None,
    };
    let replicated = primary.is_some() || replica.is_some();
    let config = Config {
        replication: primary,
        cluster: member,
        replica: replica.clone(),
        kvnode,
        ..config
    };
    if let Some(r) = &replica {
        let r = Arc::clone(r);
        std::thread::Builder::new()
            .name("replica".into())
            .spawn(move || r.follow())
            .map_err(|e| e.to_string())?;
    }
    // The handle a stop request checkpoints (issue #17).
    let to_stop = db.clone();
    let kv: Arc<dyn Kv> = Arc::new(db);
    // The keyspace cut into ranges (PLAN.md §M18): every read and write
    // routed.
    // The ranges split and merged by size (S3) and load (S4) in the
    // background while the server runs.
    let mut _balancer = None;
    let kv: Arc<dyn Kv> = if ranges {
        let r = nucleus_range::Ranged::new(kv)
            .map_err(|e| e.to_string())?
            .with_layout(nucleus_sql::ranges::layout());
        _balancer = Some(r.balance_every(range_sizes, range_load, range_check));
        Arc::new(r)
    } else {
        kv
    };
    // The key hierarchy (PLAN.md §M14.30 K1): the keyring, the secrets'
    // key in it.
    let ring = crate::keys::install(
        dir,
        &kv,
        key_options.settings(dir),
        secrets_key.map(Into::into),
        subject_keys.map(Into::into),
    )?;
    // The server's other databases (PLAN.md §M30 A11).  Not yet with
    // replicas: they would follow the main one alone.
    let files = (!replicated).then(|| {
        Arc::new(crate::databases::Files::new(
            dir,
            to_stop.clone(),
            key_options.clone(),
            options,
            Arc::clone(&config.registry),
            schedules,
            ring,
        ))
    });
    if let Some(files) = &files {
        let host = Arc::clone(files) as Arc<dyn nucleus_sql::databases::Host>;
        for (name, e) in nucleus_sql::databases::open_all(&kv, host).map_err(|e| e.message)? {
            nucleus_platform::log!("nucleus: database {name} did not open: {}", e.message);
        }
    } else {
        let txn = kv
            .begin(nucleus_kv::TxnOptions::read_only())
            .map_err(|e| e.to_string())?;
        if !nucleus_sql::databases::all(&*txn)
            .map_err(|e| e.message)?
            .is_empty()
        {
            return Err(
                "server: a server with several databases is not replicated yet: drop the others, \
                 or start it without --replication and --replica-of"
                    .into(),
            );
        }
    }
    let mcp = mcp_origins
        .iter()
        .fold(nucleus_mcp::http::Mcp::new(mcp_options), |m, o| {
            m.allow_origin(o)
        });
    fronts.add(Arc::new(
        nucleus_web::Web::new()
            .with(Arc::new(nucleus_graphql::Graphql::default()))
            .with(Arc::new(nucleus_rest::Rest::default()))
            .with(Arc::new(mcp)),
    ))?;
    let mut plan = vec![("ncp".to_string(), listen)];
    plan.extend(extra);
    let mut listeners = Vec::new();
    for (name, addr) in plan {
        let front = fronts.get(&name).ok_or_else(|| {
            format!(
                "server: no front end {name} (there are: {})",
                fronts.names().join(", ")
            )
        })?;
        let addr = addr.unwrap_or_else(|| front.default_addr());
        let l = crate::supervise::bind(&addr, "")?;
        listeners.push((Arc::clone(front), l));
    }
    // The nucleus protocol on a Unix socket too (PLAN.md §M14.33 R2): a
    // client on this machine skips loopback TCP.  (Elsewhere a socket
    // given is refused: `bind_socket`.)
    #[cfg_attr(not(unix), allow(unused_variables))]
    let local_listener = match &socket {
        Some(path) => Some(bind_socket(path)?),
        None => None,
    };
    // Beyond loopback, not with the default password (while the database
    // is unclaimed and so takes it) or without authentication — unless told.
    let exposed: Vec<String> = listeners
        .iter()
        .filter_map(|(_, l)| l.local_addr().ok())
        .filter(|a| !a.ip().is_loopback())
        .map(|a| a.to_string())
        .collect();
    if let Some(from) = &superuser_from {
        if kv.is_replica() {
            nucleus_platform::log!(
                "nucleus: --superuser-from is the primary's to say: a replica has its setting"
            );
        } else {
            nucleus_sql::Session::new(Arc::clone(&kv))
                .execute(&format!(
                    "ALTER DATABASE nucleus SET superuser_from = '{}'",
                    from.replace('\'', "''")
                ))
                .map_err(|e| format!("--superuser-from: {}", e.message))?;
        }
    }
    if !exposed.is_empty() && !no_auth {
        let txn = kv
            .begin(nucleus_kv::TxnOptions::read_only())
            .map_err(|e| e.to_string())?;
        let from = nucleus_sql::dbsettings::get(&*txn, nucleus_sql::superusers::SETTING)
            .map_err(|e| e.message)?;
        if from == "any" {
            nucleus_platform::log!(
                "nucleus: administrators may log in from any address (superuser_from = any): \
                 unless they must, ALTER DATABASE nucleus SET superuser_from = 'local'"
            );
        }
    }
    // Foreign servers an earlier release defined and this one refuses.
    let (refused, weak) = {
        let txn = kv
            .begin(nucleus_kv::TxnOptions::read_only())
            .map_err(|e| e.to_string())?;
        let mut weak = nucleus_sql::foreign::weak_servers(&*txn).map_err(|e| e.message)?;
        for (_, db, store) in nucleus_sql::databases::beside(&kv).map_err(|e| e.message)? {
            let Some(store) = store else { continue };
            let txn = store
                .begin(nucleus_kv::TxnOptions::read_only())
                .map_err(|e| e.to_string())?;
            let its = nucleus_sql::foreign::weak_servers(&*txn).map_err(|e| e.message)?;
            weak.extend(
                its.into_iter()
                    .map(|(name, how)| (format!("{db}.{name}"), how)),
            );
        }
        (
            nucleus_sql::foreign::refused_servers(&*txn).map_err(|e| e.message)?,
            weak,
        )
    };
    for (name, how) in weak {
        nucleus_platform::log!(
            "nucleus: WARNING: the link to foreign server \"{name}\" {}: ALTER SERVER, or \
             ALTER DATABASE nucleus SET foreign_tls = 'verified' to refuse such",
            match how {
                "unverified" => "is encrypted for whoever answers, its certificate unchecked",
                "if offered" => "is encrypted only if the other side offers it",
                _ => "is not encrypted",
            }
        );
    }
    for (name, e) in refused {
        nucleus_platform::log!(
            "nucleus: WARNING: foreign server \"{name}\" is not used until altered (ALTER SERVER): \
             {}",
            e.message
        );
    }
    // Replicas and nodes reach this one here.
    if !exposed.is_empty()
        && config.tls.is_none()
        && (config.replication.is_some() || config.cluster.is_some() || config.kvnode.is_some())
    {
        const OPEN: &str = "replicas and other servers would be answered unencrypted";
        if !insecure {
            return Err(format!(
                "server: refusing to listen on {}: {OPEN}: give --tls-cert, --tls-key and \
                 --peer-tls-ca, listen on loopback, or say --insecure",
                exposed.join(", ")
            ));
        }
        nucleus_platform::log!("nucleus: WARNING: {OPEN} (--insecure)");
        nucleus_server::replication::in_the_clear();
    }
    // A password meant and not there (`-e NUCLEUS_PASSWORD=$UNSET`): the
    // default one in its place is what nobody asked for, --insecure or not.
    let meant = weak_password && std::env::var("NUCLEUS_PASSWORD").is_ok_and(|p| p.is_empty());
    if !exposed.is_empty() && (!insecure || meant) {
        let unclaimed = || -> Result<bool, String> {
            let txn = kv
                .begin(nucleus_kv::TxnOptions::read_only())
                .map_err(|e| e.to_string())?;
            nucleus_sql::roles::unclaimed(&*txn).map_err(|e| e.message)
        };
        // The console's page sends its password in the request: beyond
        // loopback, over TLS only.
        let console_plain = config.tls.is_none()
            && listeners.iter().any(|(f, l)| {
                f.name() == "console" && l.local_addr().is_ok_and(|a| !a.ip().is_loopback())
            });
        const CLAIM: &str = "claim the database (nucleus init), give --password, or say --insecure";
        let why = if insecure {
            unclaimed()?.then_some((
                "with the default password: NUCLEUS_PASSWORD is empty",
                "give it a value, or do not set it",
            ))
        } else if no_auth {
            Some(("without authentication (--no-auth)", CLAIM))
        } else if console_plain {
            Some((
                "with the console over plain HTTP (its page sends the password)",
                "give --tls-cert and --tls-key, listen on loopback, or say --insecure",
            ))
        } else if weak_password && unclaimed()? {
            Some((
                "with the default password while the database is unclaimed",
                CLAIM,
            ))
        } else {
            None
        };
        if let Some((why, what)) = why {
            return Err(format!(
                "server: refusing to listen on {} {why}: {what}",
                exposed.join(", ")
            ));
        }
    }
    let mut shown: Vec<String> = listeners
        .iter()
        .map(|(f, l)| {
            let what = match f.name() {
                "ncp" => "nucleus protocol",
                "pg" => "PostgreSQL compatibility",
                "console" => "web console",
                "web" => "nucleus protocol over WebSocket and HTTP",
                "grpc" => "gRPC",
                other => other,
            };
            l.local_addr()
                .map(|a| format!("{a} ({what})"))
                .map_err(|e| e.to_string())
        })
        .collect::<Result<_, _>>()?;
    if let Some(path) = &socket {
        shown.push(format!("{path} (nucleus protocol, Unix socket)"));
    }
    if let Some(a) = metrics_addr {
        shown.push(format!("{a} (metrics and health checks)"));
    }
    // Found on the local network, when asked (§M30 A12).
    if announce {
        let at: Vec<_> = (listeners.iter().take(1))
            .filter_map(|(_, l)| l.local_addr().ok())
            .collect();
        let (kv, config) = (Arc::clone(&kv), config.clone());
        let said = Box::new(move || {
            let w = nucleus_server::who(&*kv, &config);
            nucleus_announce::Said {
                oldest: w.oldest,
                newest: w.newest,
                tls: w.tls,
                release: w.release,
            }
        });
        match nucleus_announce::announce(&at, said) {
            Ok(a) => {
                nucleus_platform::log!(
                    "nucleus: announced on the local network as {} ({})",
                    a.name(),
                    nucleus_announce::SERVICE
                );
                *ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner()) = Some(a);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                return Err(format!("--announce: {e}"));
            }
            // (The database serves without it.)
            Err(e) => nucleus_platform::log!("nucleus: WARNING: not announced: {e}"),
        }
    }
    // Recovered, open, listening (connections wait in the listeners'
    // backlogs until they are served): ready (`/health/ready`,
    // `nucleus_ready`) — before the line saying so, which whoever started
    // the server may act on at once.
    nucleus_platform::metrics::set_ready(true);
    // And the service manager told (systemd's READY=1, the SCM's running).
    crate::supervise::ready(&format!("listening on {}", shown.join(" and ")));
    // A stop request (SIGTERM, Ctrl-C) ends the sessions and checkpoints.
    {
        let kv = Arc::clone(&kv);
        // The service manager's stop too (Windows's SCM).
        let (kv2, to_stop2, files2) = (Arc::clone(&kv), to_stop.clone(), files.clone());
        crate::supervise::on_stop(move || shut_down(&to_stop2, files2.as_deref(), kv2.as_ref()));
        nucleus_signals::on_stop(move || shut_down(&to_stop, files.as_deref(), kv.as_ref()))?;
    }
    nucleus_platform::log!(
        "nucleus {} listening on {} (database {dir}; index cache {} MB; {}{})",
        env!("CARGO_PKG_VERSION"),
        shown.join(" and "),
        nucleus_sql::index_cache() >> 20,
        config.auth.describe(),
        match (&config.tls, &config.bearer) {
            (Some(_), Some(b)) => format!("; TLS offered; {}", b.describe()),
            (Some(_), None) => "; TLS offered".to_string(),
            (None, Some(b)) => format!("; {}", b.describe()),
            (None, None) => String::new(),
        } + &config
            .directory
            .as_ref()
            .map_or(String::new(), |d| format!("; {}", d.describe()))
    );
    // How to connect, for whoever started it.
    let local = |a: std::net::SocketAddr| {
        if a.ip().is_unspecified() {
            std::net::SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), a.port())
        } else {
            a
        }
    };
    let hints: Vec<String> = listeners
        .iter()
        .filter_map(|(f, l)| Some((f.name(), local(l.local_addr().ok()?))))
        .filter_map(|(name, a)| match name {
            "ncp" if a.to_string() == "127.0.0.1:20035" => Some("nucleus sql".to_string()),
            "ncp" => Some(format!("nucleus sql -h {a}")),
            "console" => Some(format!(
                "{}://{a}/ (the console)",
                if config.tls.is_some() {
                    "https"
                } else {
                    "http"
                }
            )),
            "web" => Some(if config.tls.is_some() {
                format!(
                    "wss://{a}/ncp, https://{a}/ncp (the nucleus protocol over WebSocket, HTTP)"
                )
            } else {
                format!("ws://{a}/ncp, http://{a}/ncp (the nucleus protocol over WebSocket, HTTP)")
            }),
            "grpc" => Some(format!(
                "{a} (gRPC, nucleus.v1.Nucleus{})",
                if config.tls.is_some() { ", TLS" } else { "" }
            )),
            "pg" => Some(format!(
                "psql -h {} -p {} -U {shown_user}",
                a.ip(),
                a.port()
            )),
            _ => None,
        })
        .chain(socket.iter().map(|p| format!("nucleus sql -h {p}")))
        .collect();
    if let Some(o) = otlp_shown {
        nucleus_platform::log!("metrics: OTLP to {o}");
    }
    if !hints.is_empty() {
        nucleus_platform::log!("connect: {}", hints.join("  or  "));
    }
    nucleus_server::maintain_with(
        Arc::clone(&kv),
        nucleus_server::Stop::new(),
        Arc::clone(&config.registry),
    );
    if let Some(s) = schedule {
        nucleus_platform::log!(
            "backups: to {} every {}s, a full one every {}{}{}",
            s.to,
            s.every.as_secs(),
            s.full_every,
            s.keep
                .map_or(String::new(), |k| format!(", the last {k} full ones kept")),
            backup_key_id
                .as_ref()
                .map_or(String::new(), |id| format!(", encrypted (key {id})"))
        );
        nucleus_server::backups::start(Arc::clone(&kv), s, nucleus_server::Stop::new());
    }
    if let Some(t) = restore_tests {
        nucleus_platform::log!(
            "restore tests: of {} every {}s, in {}",
            t.to,
            t.every.as_secs(),
            t.scratch.display()
        );
        nucleus_server::backups::start_restore_tests(
            Arc::clone(&kv),
            Arc::clone(&config.registry),
            t,
            nucleus_server::Stop::new(),
        );
    }
    // The embedding columns' jobs (§M14.22 E4b), off the sessions — on a
    // primary: a replica gets the vectors with its primary's commits.
    if !kv.is_replica() {
        nucleus_sql::embedding::serve(Arc::clone(&kv), Arc::clone(&config.registry));
    }
    // The schedules (§M30 A10): a replica's from when it is a primary, a
    // cluster's on whichever server comes first.
    let _runners: Vec<_> = std::iter::once((&kv, true))
        .chain(cluster_sql.as_ref().map(|(_, ckv)| (ckv, false)))
        .filter(|_| schedules)
        .map(|(kv, alone)| {
            nucleus_sql::schedules::serve(Arc::clone(kv), Arc::clone(&config.registry), alone)
        })
        .collect();
    #[cfg(unix)]
    if let Some(l) = local_listener {
        let (kv, config) = (Arc::clone(&kv), config.clone());
        std::thread::spawn(move || {
            if let Err(e) = nucleus_server::serve_local(l, kv, config) {
                nucleus_platform::log!("nucleus: socket listener stopped: {e}");
            }
        });
    }
    if let Some((l, ckv)) = cluster_sql {
        let config = config.clone();
        std::thread::spawn(move || {
            if let Err(e) = nucleus_server::serve(l, ckv, config) {
                nucleus_platform::log!("nucleus: cluster SQL listener stopped: {e}");
            }
        });
    }
    let mut listeners = listeners.into_iter();
    let (first, first_listener) = listeners.next().expect("ncp");
    for (front, l) in listeners {
        let (kv, config) = (Arc::clone(&kv), config.clone());
        std::thread::spawn(move || {
            let name = front.name().to_string();
            if let Err(e) = serve_front_end(front, l, kv, config) {
                nucleus_platform::log!("nucleus: {name} listener stopped: {e}");
            }
        });
    }
    serve_front_end(first, first_listener, kv, config).map_err(|e| e.to_string())
}

/// This server announced (`--announce`), until it stops.
static ANNOUNCED: std::sync::Mutex<Option<nucleus_announce::Announced>> =
    std::sync::Mutex::new(None);

/// A stop request (issue #17), as PostgreSQL's fast shutdown: not ready
/// any more; every statement refused and the running ones stopped
/// (`57P01`, [`nucleus_sql::budget::stop_all`]); the commits under way
/// waited for (as long as the transactions running keep ending, 2 s at
/// most — one left open by an idle session never commits now); then a
/// checkpoint, so the next start replays nothing, and the process ends.
/// Without the checkpoint nothing would be lost either — every
/// acknowledged commit is in the WAL — only the next start would be
/// slower.
fn shut_down(db: &nucleus_kv::Database, files: Option<&crate::databases::Files>, kv: &dyn Kv) {
    use std::time::{Duration, Instant};
    // Asked by two (a signal and the SCM's stop at a Windows shutdown):
    // stopped once, by the first.
    static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STOPPING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    drop(ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner()).take());
    let started = Instant::now();
    nucleus_platform::metrics::set_ready(false);
    crate::supervise::stopping();
    nucleus_sql::budget::stop_all();
    nucleus_platform::log!(
        "nucleus: asked to stop: statements refused, a checkpoint next (ask again to stop at once)"
    );
    // A node of a cluster's ranges hands its leaderships to the others
    // first (PLAN.md §M29 U5: none of its ranges waits out an election
    // while it is down — for an upgrade, node by node).
    if let Some(n) = nucleus_server::kvnode::published() {
        let still = n.leave(Duration::from_secs(2));
        nucleus_platform::log!(
            "nucleus: the node's leaderships handed over{}",
            if still == 0 {
                String::new()
            } else {
                format!(" but {still} (2 s up)")
            }
        );
    }
    let (mut left, mut since) = (kv.running(), Instant::now());
    while left > 0
        && started.elapsed() < Duration::from_secs(2)
        && since.elapsed() < Duration::from_millis(100)
    {
        std::thread::sleep(Duration::from_millis(5));
        let now = kv.running();
        if now != left {
            (left, since) = (now, Instant::now());
        }
    }
    let others = files.map_or(Ok(()), |f| f.checkpoint());
    match db.checkpoint().and(others) {
        Ok(()) => {
            nucleus_platform::log!(
                "nucleus: stopped: checkpoint taken in {} ms",
                started.elapsed().as_millis()
            );
            crate::supervise::exit(0)
        }
        Err(e) => {
            nucleus_platform::log!(
                "nucleus: stopped without a checkpoint ({e}): the next start replays the WAL"
            );
            crate::supervise::exit(1)
        }
    }
}

/// A Unix socket listening at `path`: a socket file left by a server no
/// longer running is replaced; one a server answers on is refused.
#[cfg(unix)]
fn bind_socket(path: &str) -> Result<std::os::unix::net::UnixListener, String> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(format!(
                "--socket {path}: a file that is not a socket is there"
            ));
        }
        if UnixStream::connect(path).is_ok() {
            return Err(format!("--socket {path}: a server listens there already"));
        }
        std::fs::remove_file(path).map_err(|e| format!("--socket {path}: {e}"))?;
    }
    UnixListener::bind(path).map_err(|e| format!("cannot listen on {path}: {e}"))
}

#[cfg(not(unix))]
fn bind_socket(path: &str) -> Result<(), String> {
    Err(format!(
        "--socket {path}: Unix sockets are not supported here"
    ))
}

/// A primary replaced (§M17.5 R7): said once; with `--rejoin`, its
/// directory marked to be set aside and the process ended (75,
/// EX_TEMPFAIL: a supervisor's `Restart=on-failure` starts it again, a
/// replica of the new primary).
fn watch_replaced(
    m: &nucleus_server::cluster::Member,
    dir: &str,
    rejoin: bool,
    lease: std::time::Duration,
) {
    loop {
        std::thread::sleep(lease / 2);
        let Some(epoch) = m.replaced() else {
            continue;
        };
        if !rejoin {
            nucleus_platform::log!(
                "nucleus: cluster: replaced by epoch {epoch}: it takes no writes again; \
                 started with --rejoin it follows the new primary (seeded anew)"
            );
            while m.replaced().is_some() {
                std::thread::sleep(lease);
            }
            continue;
        }
        match nucleus_server::cluster::mark_rejoin(
            Path::new(dir),
            nucleus_server::cluster::Rejoin::SetAside(epoch),
        ) {
            Ok(()) => {
                nucleus_platform::log!(
                    "nucleus: cluster: replaced by epoch {epoch}: exiting (75) to rejoin as a \
                     replica (--rejoin)"
                );
                crate::supervise::exit(75);
            }
            Err(e) => {
                nucleus_platform::log!("nucleus: cluster: replaced by epoch {epoch}: {dir}: {e}");
                std::thread::sleep(lease * 4);
            }
        }
    }
}
/// Whether `host[:port]` is this machine's loopback by what is written (a
/// name is looked up when it is connected to, and checked again).
fn on_this_machine(at: &str) -> bool {
    let host = match at.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => at,
    };
    nucleus_client::is_loopback(host)
}
