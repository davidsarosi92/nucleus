// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `nucleus` command-line tool.

mod admin;
mod branch;
mod cluster;
mod codegen;
mod databases;
mod dump;
mod identify;
mod init;
mod keys;
mod kv;
mod mcp;
mod migrate;
mod promote;
mod restore;
mod server;
mod service;
mod sql;
mod status;
mod supervise;
mod upgrade;

use std::process::ExitCode;

const USAGE: &str = "\
usage:
  nucleus --version
  nucleus init <dir> [--user <name>] [--superuser-from local|<networks>|any]
                                    the database's first administrator (default
                                    admin), the password from NUCLEUS_PASSWORD
                                    or standard input; administrators log in from
                                    this machine only, unless told
  nucleus admin add <dir> <name>    another administrator, for access lost: the
                                    server stopped, on its own machine
  nucleus admin password <dir> <name>
                                    another password for an administrator, so too
  nucleus kv <dir> get <key>
  nucleus kv <dir> put <key> <value>
  nucleus kv <dir> delete <key>
  nucleus kv <dir> scan [<prefix>]
  nucleus kv <dir> checkpoint | vacuum
  nucleus kv <dir>                  interactive shell (type `help`)
  nucleus sql [<dir> | :memory:] [-h <host[:port]>] [-U <user>] [-d <db>] [-c <sql>]
              [the root key's options of nucleus server, for a <dir>]
                                    SQL shell (also `ncsql`): a local database (or
                                    one in memory, gone at the end) or a server;
                                    a script on stdin, or one command
  nucleus migrate new <name> | status | up [--to <v>] | down [--to <v> | --all]
                  [<dir>] [connection options of nucleus sql] [--dir <migrations>]
                                    versioned migration files, each applied in
                                    one transaction with its record
  nucleus dump --schema [<dir>] [connection options of nucleus sql]
                                    the schema as the SQL that makes it
  nucleus codegen <ts|rust|python|java|proto> [<dir>] [connection options of nucleus sql]
                  [--out <file>] [--tables <a,b> | --queries <file|dir>]
                  [--import <m>] [--package <p>] [--class <c>]
                                    a type per table for the language's driver,
                                    with its SELECT and a function reading a row;
                                    or a typed function per named query;
                                    proto: the tables' gRPC services
  nucleus witness <dir> --cluster <name>@<host:port>,… --member <name>
                 [--listen <addr>] [--lease <ms>]
                                    a cluster member without data: it votes
                                    when a primary is to be elected and grants
                                    the primary its lease (DOCS §9, Failover)
  nucleus identify <host[:port]> …  whether nucleus answers there, its protocol's
                                    versions, whether it speaks TLS: no login
  nucleus promote [connection options of nucleus sql]
                                    makes the replica server it connects to
                                    the primary of a new epoch (nc_promote());
                                    stop the old primary first
  nucleus cluster status [connection options of nucleus sql]
                                    every member of the server's cluster, each
                                    asked: role, epoch, lease, lag or replicas
                                    (nc_catalog.cluster, nc_catalog.replication)
  nucleus cluster init <dir> --address <host:port> [--locality k=v,…] [--replicas <n>]
                  [--timestamps oracle|hlc[:ms]]
  nucleus cluster nodes | kv … | decommission <node> [--wait]
                  [connection options of nucleus sql]
                                    the cluster's ranges (PLAN.md §M20): a new
                                    cluster's first node; its nodes
                                    (nc_catalog.nodes); the replicated
                                    key-value store; a node moved off and let
                                    go (nucleus cluster --help)
  nucleus status [<dir>] [connection options of nucleus sql]
                                    a server's health for people: ready or not,
                                    sessions, transactions, statements and their
                                    latencies, the page cache, the files' sizes,
                                    refused logins (from nc_catalog.metrics)
  nucleus mcp [<dir>] [connection options of nucleus sql] [--allow-writes]
              [--memory] [--max-rows <n>] [--timeout <ms>]
                                    a Model Context Protocol server on stdin and
                                    stdout, for AI assistants: list, describe,
                                    sample and query (read-only unless
                                    --allow-writes); --memory: remember, recall,
                                    forget
  nucleus service install | uninstall | check | status [--instance <name>] …
                                    nucleus as this machine's service (systemd,
                                    launchd, Windows's Service Control Manager),
                                    started at boot (nucleus service --help)
  nucleus upgrade <dir> status | check | finalize | forget-backup
                  [--upgrade-backup on|off|<dir>] [--upgrade-backup-keep <duration>]
                                    a database a newer release opens is backed
                                    up, then upgraded (PLAN.md §M29): its level
                                    and the last upgrade; what an open would do;
                                    the upgrade now (the server stopped); the
                                    backup dropped (kept 30 days, or until the
                                    next upgrade)
  nucleus server [<dir>] [--config <file>] [--service] [--log-file <file>]
                     [--listen <addr:port>] [--socket <path>] [--pg-compat [<addr:port>]] [--mongo-compat [<addr:port>]]
                     [--console [<addr:port>]] [--web [<addr:port>]] [--grpc [<addr:port>]]
                     [--mcp-allow-writes] [--mcp-memory] [--mcp-allow-erasure] [--mcp-origin <origin> …]
                     [--front-end <name> [<addr:port>]] [--metrics [<addr:port>]] [--no-database-metrics] [--otlp <url>]
                     [--user <name>] [--password <pw> (or NUCLEUS_PASSWORD)] [--no-auth] [--superuser-from local|<networks>|any (or NUCLEUS_SUPERUSER_FROM)] [--no-schedules] [--announce] [--log-queries]
                     [--tls-cert <pem file> --tls-key <pem file> [--tls-client-ca <pem file>]]
                     [--oidc-issuer <url> --oidc-audience <name> [--oidc-jwks <file>]
                      [--oidc-user-claim <claim>] [--oidc-role-claim <claim>]]
                     [--ldap-url <url> (--ldap-bind-dn <template with {user}> |
                      --ldap-search-base <dn> [--ldap-search-attribute <attr>]
                      [--ldap-search-dn <dn> --ldap-search-password <pw>])
                      [--ldap-starttls] [--ldap-ca <pem file>]]
                     [--trusted-proxy <cidr> …] [--max-connections <n>]
                     [--login-timeout <seconds>] [--client-check <seconds>]
                     [--insecure]
                     [--confidential]
                     [--sync ordered|full] [--wal minimal|full] [--cache <size>]
                     [--index-cache <size>] [--secrets-key <file>] [--subject-keys <file>]
                     [--history <duration>] [--ranges [--range-split <size>]
                      [--range-load <requests/s>] [--range-check <duration>]]
                     [--backup-key <file>]
                     [--root-key <file> | --root-key-env <var> | --root-passphrase-env <var>
                      | --root-kms <scheme>:<key>]
                     [--old-key-files remove|keep|manual] [--encrypt-backups yes|no]
                     [--encrypt-data yes|no]
                     [--backup-to <repository> --backup-every <duration>
                      [--backup-full-every <n>] [--backup-keep <n>]
                      [--restore-test-every <duration> [--restore-test-dir <dir>]]]
                     [--replication [--sync-replicas <k>] [--max-slot-log <MiB>]
                      [--replication-timeout <s>]] [--peer-tls-ca <file>]
                     [--cluster <name>@<host:port>,… [--member <name>] [--lease <ms>]
                      [--rejoin]]
                     [--replica-of <host:port> [--replica-slot <name>]
                      [--replica-user <name>] [--replica-password <pw> (or
                      NUCLEUS_REPLICA_PASSWORD)]]
                     [--join <host:port>,…] [--locality k=v,…] [--advertise <host:port>]
                     [--node-dead-after <s>] [--node-history <s>]
                     [--cluster-sql <host:port>]
                     [--upgrade auto|hold] [--upgrade-backup on|off|<dir>]
                     [--upgrade-backup-keep <duration>]
                                    the server: --config reads its settings
                                    from a file (key = value lines, a flag's
                                    name without --; data = the directory;
                                    the command line's flags after them);
                                    --service: run by a service manager
                                    (systemd told when it is ready, Windows's
                                    SCM its status); --log-file: the log
                                    there with each line's time, not on
                                    stderr; a port taken or the directory in
                                    use exits 78; the nucleus protocol (default
                                    127.0.0.1:20035), and with --pg-compat (the
                                    front end `pg`) also PostgreSQL's (default
                                    127.0.0.1:5432), with --mongo-compat (the
                                    front end `mongo`) MongoDB's wire protocol
                                    for mongosh and MongoDB's drivers (default
                                    127.0.0.1:27017), with --console a web console
                                    (default 127.0.0.1:20036; beyond loopback
                                    over TLS only), with --web the nucleus
                                    protocol over WebSocket and HTTP for
                                    browsers and edge runtimes (ws://…/ncp,
                                    http://…/ncp; default 127.0.0.1:20039; MCP
                                    over HTTP at /mcp, its tools read-only
                                    unless the --mcp- flags offer more), with
                                    --grpc gRPC (nucleus.v1.Nucleus over
                                    HTTP/2; default 127.0.0.1:20040), with --metrics Prometheus's
                                    GET /metrics and the health checks
                                    /health/live and /health/ready (default
                                    127.0.0.1:20037; beyond loopback over TLS
                                    unless --insecure; they name each database
                                    unless --no-database-metrics), with --otlp the metrics
                                    pushed to an OpenTelemetry collector
                                    with a span per statement (OTLP/HTTP; or
                                    OTEL_EXPORTER_OTLP_ENDPOINT, _HEADERS,
                                    OTEL_METRIC_EXPORT_INTERVAL,
                                    OTEL_TRACES_SAMPLER[_ARG]);
                                    clients log in as
                                    nucleus / nucleus unless changed; with a
                                    certificate, TLS for clients that ask; with
                                    a client CA, a client certificate naming
                                    the user logs it in without a password; with
                                    an OIDC issuer, its identity tokens log in;
                                    with LDAP, the directory checks the passwords
                                    of roles without their own (over TLS).  Beyond
                                    loopback it refuses the default password of an
                                    unclaimed database and --no-auth unless --insecure;
                                    --no-schedules runs no CREATE SCHEDULE's
                                    statements here;
                                    --announce tells the local network that a
                                    nucleus server is here (DNS-SD);
                                    --sync full flushes the drive's cache at each
                                    commit (on macOS; the default, ordered, keeps
                                    writes in order without it); --wal full logs
                                    a new index's entries too (the default,
                                    minimal, checkpoints at its commit instead);
                                    --cache sets the page cache (default 128MB;
                                    PostgreSQL's shared_buffers); --index-cache
                                    the decoded index objects kept (HNSW graphs,
                                    text segments; default a quarter of the
                                    machine's memory); the root key wrapping
                                    the database's keys (kept wrapped in
                                    <dir>.keyring): --root-key a file (64 hex
                                    digits; or NUCLEUS_ROOT_KEY_FILE),
                                    --root-key-env a variable holding one,
                                    --root-passphrase-env a passphrase's
                                    variable, --root-kms a key management
                                    service's key that never leaves it
                                    (aws-kms:<key id, ARN or alias/…>, the
                                    AWS SDKs' variables;
                                    vault-transit:[<mount>/]<key>,
                                    VAULT_ADDR, VAULT_TOKEN, …;
                                    gcp-kms:projects/…/cryptoKeys/<k>,
                                    Google's application default
                                    credentials; azure-kv:<vault>/<key>,
                                    AZURE_TENANT_ID, AZURE_CLIENT_ID, … or
                                    a managed identity; pkcs11:token=<t>;
                                    object=<k>?module-path=<lib>&pin-source=
                                    <file>, an HSM's AES key; attested-aws-kms:,
                                    attested-azure-kv:, attested-kbs: a root
                                    released only to this TEE's measurement)
                                    — by default <dir>.root-key, made at
                                    first use; --confidential: inside an
                                    attested TEE, refuses to start without
                                    an attested-…: root, TLS, authentication;
                                    --old-key-files: the key files of before
                                    (<dir>.secrets-key, …)
                                    taken into the keyring and removed (the
                                    default), kept with a warning, or left for
                                    nucleus keys import; --encrypt-backups:
                                    backups encrypted unasked (default yes
                                    with a root given, no with the default
                                    one); --encrypt-data: a new database
                                    made encrypted, its pages, logs and
                                    scratch files (the same default; an
                                    existing one: nucleus keys <dir>
                                    encrypt); --secrets-key the old file
                                    of the secrets' key, taken in from
                                    (default <dir>.secrets-key); --subject-keys the file
                                    of the keys each subject's rows are sealed
                                    with in backups, destroyed by FORGET
                                    SUBJECT (default <dir>.subject-keys); --history keeps every
                                    snapshot of that long ago readable (7d,
                                    12h, '30 minutes'; AS OF TIMESTAMP;
                                    default none); --ranges cuts the
                                    keyspace into ranges (ALTER TABLE …
                                    SPLIT AT, nc_catalog.ranges; the
                                    distributed layer's first step), each
                                    split past --range-split bytes
                                    (default 256MB), merged below a quarter
                                    of it, split by load past --range-load
                                    requests a second (default 2500; 0
                                    none), checked each --range-check
                                    (default 10s);
                                    --backup-to backs up
                                    each --backup-every (1d, 6h) to a
                                    repository (BACKUP TO's), each
                                    --backup-full-every-th backup (default
                                    7) a full one, the others incremental,
                                    the last --backup-keep full ones kept
                                    with those after them; --backup-key the
                                    file of the key (64 hex digits: openssl
                                    rand -hex 32; or NUCLEUS_BACKUP_KEY_FILE)
                                    backups are encrypted with;
                                    --restore-test-every restores the last
                                    backup into --restore-test-dir (default
                                    <dir>.restore-test) and checks it;
                                    --replication serves read replicas
                                    (a superuser's login; a slot each,
                                    kept in <dir>/replication-slots,
                                    holds the log for its replica;
                                    --max-slot-log drops a slot holding
                                    more, its replica seeded again;
                                    nc_drop_slot(name) drops one;
                                    --replication-timeout: a replica's
                                    stream silent that long is cut, on
                                    either side (default 60);
                                    --peer-tls-ca: members reach each
                                    other over TLS 1.3 and show each
                                    other --tls-cert, checked against
                                    it; needed beyond loopback, else
                                    --insecure);
                                    --sync-replicas k: a commit is
                                    visible and answered once k
                                    replicas have it (nc_last_commit()
                                    and nc_wait_commit(token, ms) read
                                    one's own writes on a replica);
                                    --cluster names the other members
                                    (with a witness): a primary takes
                                    writes while a majority grants its
                                    lease (default 5000 ms), a replica
                                    whose primary is silent is elected
                                    and promoted; --rejoin: a primary
                                    replaced exits (75), and started
                                    again sets its directory aside
                                    (<dir>.forked-<epoch>) and follows
                                    the new primary, seeded anew;
                                    --replica-of makes this server a
                                    read-only replica of that primary:
                                    a new directory seeded from its
                                    snapshot, then following its commits
                                    as --replica-user (default: --user)
                                    in --replica-slot (default replica);
                                    --join makes it a node of the cluster's
                                    ranges, joining by those (a directory
                                    made a node by nucleus cluster init, or
                                    one before, is one without), standing
                                    at --locality, reached at --advertise
                                    (default --listen); its replicas are
                                    replaced once it is unheard for
                                    --node-dead-after (default 300; give
                                    every node the same: any may run the
                                    driver); versions written over are
                                    kept for --node-history (default 14400,
                                    4 hours; every node the same): how long
                                    a transaction may run and how far back
                                    AS OF reads; --cluster-sql serves SQL on
                                    the cluster's ranges there, every
                                    transaction across them (§M21)
  nucleus branch <dir> create <name> [--from <branch>] [--at <time> --history <duration>]
                 | list | drop <name> | reset <name>
                                    a local database's branches: a copy made in
                                    constant time and space, writable on its
                                    own (nucleus sql <dir> -d <name>; a
                                    server's: CREATE BRANCH, and clients name
                                    the branch as their database); --at: as it
                                    was then, within the history the server
                                    keeps (its --history, given again)
  nucleus keys <dir> list | import [the root key's options of nucleus server]
                                    the key hierarchy: the root and the data
                                    keys it wraps (ids, custody, where — never
                                    a key; also nc_catalog.keys); import takes
                                    the old key files in (with the server
                                    stopped)
  nucleus keys <dir> encrypt [the root key's options of nucleus server]
                                    a database in the clear encrypted in
                                    place under a new data key (the server
                                    stopped; its pages, logs and scratch
                                    files from then on)
  nucleus keys <dir> rotate-root --to-root-key <file> | --to-root-key-env <var>
                 | --to-root-passphrase-env <var> | --to-root-kms <scheme>:<key>
                 | --to-managed-root
                 [the root key's options of nucleus server]
                                    a new root: the data keys wrapped again
                                    (seconds; the server stopped)
  nucleus keys <dir> rotate data|secrets|subjects|backup [the root key's options]
                                    a new data key: what the old one sealed
                                    sealed again (backup: the next backup a
                                    full one; data: online too, by the SQL
                                    ROTATE KEY data)
  nucleus restore <repository> <dir> [--at <commit|backup|time>]
                 [--subject-keys <file>] [--backup-key <file>]
                 [the root key's options of nucleus server]
  nucleus restore <repository> --test [--subject-keys <file>] [--backup-key <file>]
                 [the root key's options of nucleus server]
                                    a new database in <dir> from the backups
                                    BACKUP TO '<repository>' wrote: the last,
                                    or the last by --at (a commit, a backup's
                                    directory such as 000003-incr, or a time
                                    such as '2026-11-15 14:05:00+01') — its
                                    full backup and the incremental ones
                                    after it; indexes and statistics made
                                    again from the rows; the rows of subjects
                                    whose keys FORGET SUBJECT destroyed left
                                    out (keys from <file>, default
                                    <dir>.subject-keys); <repository> may be
                                    s3://bucket/prefix (AWS_ACCESS_KEY_ID,
                                    AWS_SECRET_ACCESS_KEY, AWS_REGION,
                                    AWS_ENDPOINT_URL for MinIO and others);
                                    an encrypted backup needs the root key
                                    that wrapped its key (--root-key …: the
                                    backup's keys then go into <dir>.keyring)
                                    or its key (--backup-key, or
                                    NUCLEUS_BACKUP_KEY_FILE); --test restores
                                    the last backup into a temporary
                                    database, checks it (rows, indexes,
                                    foreign keys, the audit chain) and
                                    removes it

Keys and values are text; write any byte as \\xNN (and a backslash as \\\\).
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    sql::registry();
    // Repositories of backups in object storage (BACKUP TO 's3://…').
    nucleus_s3::register();
    nucleus_aws_kms::register();
    nucleus_vault_transit::register();
    nucleus_gcp_kms::register();
    nucleus_azure_kv::register();
    nucleus_pkcs11::register();
    nucleus_confidential::register();
    // The commands that take a directory first: their help is this one
    // (not a database named `--help`).
    if matches!(
        args.first().map(String::as_str),
        Some("init" | "admin" | "kv" | "server" | "restore" | "keys" | "branch" | "upgrade")
    ) && matches!(args.get(1).map(String::as_str), Some("--help" | "-h"))
    {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let result = match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            // The Appropriate Legal Notices (AGPL-3.0 section 0; COPYRIGHT).
            // Then the versions docs/compatibility.md matches against
            // (PLAN.md §M28 D1).
            println!(
                "nucleus {}\n\
                 protocol {}–{}, store format {} (reads {}–{}), extension API {}, level {} (opens {}–{})\n\
                 Copyright (C) 2026 Dávid Sárosi. Original author: Dávid Sárosi.\n\
                 License AGPL-3.0-only <https://www.gnu.org/licenses/agpl-3.0.html>.\n\
                 This is free software: you are free to change and redistribute it.\n\
                 There is NO WARRANTY, to the extent permitted by law.",
                env!("CARGO_PKG_VERSION"),
                nucleus_wire::MIN_VERSION,
                nucleus_wire::VERSION,
                nucleus_storage::pager::FORMAT_VERSION,
                nucleus_storage::pager::OLDEST_FORMAT_VERSION,
                nucleus_storage::pager::FORMAT_VERSION,
                nucleus_sql::ext::API_VERSION,
                nucleus_storage::compat::LEVEL,
                nucleus_storage::compat::OLDEST_LEVEL,
                nucleus_storage::compat::LEVEL,
            );
            Ok(())
        }
        Some("init") => init::run(&args[1..]),
        Some("admin") => admin::run(&args[1..]),
        Some("kv") => kv::run(&args[1..]),
        Some("sql") => sql::run(&args[1..]),
        Some("mcp") => mcp::run(&args[1..]),
        // Its configuration file read in; under a service manager.
        Some("server") => return supervise::serve(&args[1..]),
        Some("restore") => restore::run(&args[1..]),
        Some("keys") => keys::run(&args[1..]),
        Some("branch") => branch::run(&args[1..]),
        Some("dump") => dump::run(&args[1..]),
        Some("migrate") => migrate::run(&args[1..]),
        Some("codegen") => codegen::run(&args[1..]),
        Some("status") => status::run(&args[1..]),
        Some("identify") => identify::run(&args[1..]),
        Some("promote") => promote::run(&args[1..]),
        Some("cluster") => cluster::run(&args[1..]),
        Some("service") => service::run(&args[1..]),
        Some("upgrade") => upgrade::run(&args[1..]),
        Some("witness") => {
            // A server whose cluster membership is all it does.
            let mut a: Vec<String> = args[1..].to_vec();
            a.push("--witness".into());
            server::run(&a)
        }
        Some("help" | "--help" | "-h") => {
            print!("{USAGE}");
            Ok(())
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nucleus: {e}");
            if supervise::is_config_error() {
                ExitCode::from(supervise::EX_CONFIG)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
