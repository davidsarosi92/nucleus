// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! TLS end to end: a server with a certificate of its own CA, and the Rust
//! client checking it, not checking it, or not asking for TLS at all.

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;

use nucleus_client::{Client, Config, Error, Value};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_tls::{ClientTls, ServerTls};

struct Ca {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl Ca {
    fn new(name: &str) -> Ca {
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name.push(rcgen::DnType::CommonName, name);
        let key = rcgen::KeyPair::generate().unwrap();
        Ca {
            cert: ca.self_signed(&key).unwrap(),
            key,
        }
    }

    /// A certificate it signs: (its PEM, its key's PEM).
    fn sign(&self, names: &[&str], common_name: &str) -> (String, String) {
        let mut p =
            rcgen::CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .unwrap();
        p.distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = p.signed_by(&key, &self.cert, &self.key).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

/// A CA, and a server certificate for `localhost` it signed: (the CA's
/// PEM, the server's chain PEM, its key PEM).
fn certificates() -> (String, String, String) {
    let ca = Ca::new("nucleus test CA");
    let (cert, key) = ca.sign(&["localhost"], "localhost");
    (ca.cert.pem(), cert, key)
}

fn start(tls: Option<ServerTls>) -> SocketAddr {
    let db: Arc<dyn Kv> = Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(1)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = nucleus_server::Config::default();
    if let Some(t) = tls {
        config = config.with_tls(Arc::new(t));
    }
    std::thread::spawn(move || nucleus_server::serve(listener, db, config));
    addr
}

fn connect(addr: SocketAddr, host: &str, tls: Option<ClientTls>) -> Result<Client, Error> {
    Client::connect(Config {
        host: host.into(),
        port: addr.port(),
        tls: tls.map(|t| Arc::new(t) as Arc<dyn nucleus_client::Tls>),
        ..Config::default()
    })
}

#[test]
fn a_verified_server_serves_over_tls() {
    let (ca, chain, key) = certificates();
    let addr = start(Some(
        ServerTls::from_pem(chain.as_bytes(), key.as_bytes()).unwrap(),
    ));
    let tls = ClientTls::with_ca_pem(ca.as_bytes()).unwrap();
    let mut c = connect(addr, "localhost", Some(tls.clone())).unwrap();
    assert_eq!(
        c.rows("SELECT 1 + 1", &[]).unwrap(),
        vec![vec![Value::Integer(2)]]
    );
    // A large result crosses many TLS records.
    let rows = c
        .rows(
            "SELECT repeat('x', 100000) FROM generate_series(1, 20)",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 20);
    // The certificate names localhost, not 127.0.0.1; Mozilla's roots do
    // not know the CA.
    assert!(connect(addr, "127.0.0.1", Some(tls)).is_err());
    assert!(connect(addr, "localhost", Some(ClientTls::new())).is_err());
    // Without verification it is encrypted all the same; and TLS is
    // offered, not required: a plain client still connects.
    let mut c = connect(addr, "localhost", Some(ClientTls::without_verification())).unwrap();
    assert_eq!(
        c.rows("SELECT 'ok'", &[]).unwrap(),
        vec![vec![Value::from("ok")]]
    );
    assert!(connect(addr, "localhost", None).is_ok());
}

#[test]
fn a_server_without_tls_refuses_a_tls_client() {
    let addr = start(None);
    assert!(connect(addr, "localhost", Some(ClientTls::without_verification())).is_err());
    assert!(connect(addr, "localhost", None).is_ok());
}

#[test]
fn bad_pem_is_refused() {
    let (_, chain, _) = certificates();
    assert!(ServerTls::from_pem(chain.as_bytes(), b"not a key").is_err());
    assert!(ServerTls::from_pem(b"", b"").is_err());
    assert!(ClientTls::with_ca_pem(b"nothing").is_err());
}

/// Mutual TLS: a client certificate of the CA the server accepts, naming
/// the user, logs it in without a password; one naming someone else, or
/// none, still needs the password; one of another CA ends the handshake.
#[test]
fn a_client_certificate_logs_its_user_in() {
    let ca = Ca::new("nucleus test CA");
    let (chain, key) = ca.sign(&["localhost"], "localhost");
    let server = ServerTls::from_pem(chain.as_bytes(), key.as_bytes())
        .unwrap()
        .accepting_client_certificates(ca.cert.pem().as_bytes())
        .unwrap();
    let addr = start(Some(server));
    let trust = || ClientTls::with_ca_pem(ca.cert.pem().as_bytes()).unwrap();
    let login = |tls: ClientTls, user: &str, password: &str| {
        Client::connect(Config {
            host: "localhost".into(),
            port: addr.port(),
            user: user.into(),
            password: Some(password.into()),
            tls: Some(Arc::new(tls)),
            ..Config::default()
        })
    };
    let (alice_cert, alice_key) = ca.sign(&[], "alice");
    let alice = || {
        trust()
            .with_client_certificate(alice_cert.as_bytes(), alice_key.as_bytes())
            .unwrap()
    };
    let mut admin = login(trust(), "nucleus", "nucleus").unwrap();
    admin
        .execute("CREATE USER alice PASSWORD 'alice-pw'", &[])
        .unwrap();
    admin
        .execute("CREATE USER root SUPERUSER PASSWORD 'root-pw'", &[])
        .unwrap();
    // Its certificate is alice's credential …
    let mut c = login(alice(), "alice", "").unwrap();
    assert_eq!(
        c.rows("SELECT current_user", &[]).unwrap(),
        vec![vec![Value::from("alice")]]
    );
    // … not anyone else's; without it, the password.
    assert!(login(alice(), "root", "").is_err());
    assert!(login(alice(), "root", "root-pw").is_ok());
    assert!(login(trust(), "alice", "").is_err());
    assert!(login(trust(), "alice", "alice-pw").is_ok());
    // A role that may not log in, does not.
    admin.execute("ALTER ROLE alice NOLOGIN", &[]).unwrap();
    assert!(login(alice(), "alice", "").is_err());
    // A certificate of another CA does not get through the handshake.
    let (other_cert, other_key) = Ca::new("another CA").sign(&[], "alice");
    let other = trust()
        .with_client_certificate(other_cert.as_bytes(), other_key.as_bytes())
        .unwrap();
    assert!(login(other, "alice", "alice-pw").is_err());
}

/// The members of a cluster over TLS (PLAN.md §M17.5 R6c): a replica
/// follows its primary over a connection whose certificate it checks,
/// logging in with a certificate of its own (no password); a member asks
/// another over TLS and is answered.
#[test]
fn members_reach_each_other_over_tls() {
    use nucleus_server::cluster::{ClusterConfig, Member};
    use nucleus_server::replication::{Primary, Replica, ReplicaConfig};
    let d = std::env::temp_dir().join(format!("nucleus-tls-members-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    for sub in ["p", "r", "w"] {
        std::fs::create_dir_all(d.join(sub)).unwrap();
    }
    let ca = Ca::new("nucleus cluster CA");
    let (chain, key) = ca.sign(&["localhost"], "localhost");
    let (member_cert, member_key) = ca.sign(&[], "nucleus");
    let server_tls = || {
        ServerTls::from_pem(chain.as_bytes(), key.as_bytes())
            .unwrap()
            .accepting_client_certificates(ca.cert.pem().as_bytes())
            .unwrap()
    };
    let member_tls = || -> Arc<dyn nucleus_client::Tls> {
        Arc::new(
            ClientTls::with_ca_pem(ca.cert.pem().as_bytes())
                .unwrap()
                .with_client_certificate(member_cert.as_bytes(), member_key.as_bytes())
                .unwrap(),
        )
    };
    let options = Options {
        replication: true,
        ..Options::default()
    };
    // The primary, serving replicas over TLS only to a certificate's user.
    let pdb = Database::open(d.join("p").join("db"), options.clone()).unwrap();
    let primary = Primary::open(pdb.clone(), &d.join("p")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let config = nucleus_server::Config {
        replication: Some(Arc::clone(&primary)),
        ..nucleus_server::Config::default()
    }
    .with_tls(Arc::new(server_tls()));
    let kv: Arc<dyn Kv> = Arc::new(pdb.clone());
    std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    let over_tls = |password: Option<&str>| Config {
        host: "localhost".into(),
        port: addr.port(),
        password: password.map(str::to_string),
        tls: Some(member_tls()),
        read_timeout: Some(std::time::Duration::from_secs(10)),
        ..Config::default()
    };
    let mut c = Client::connect(over_tls(Some("nucleus"))).unwrap();
    c.execute("CREATE TABLE t (id bigint PRIMARY KEY)", &[])
        .unwrap();
    c.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    let rdb = Database::open(d.join("r").join("db"), options).unwrap();
    let r = Replica::start(
        rdb.clone(),
        ReplicaConfig {
            primary: over_tls(None),
            slot: "r1".into(),
            alternates: Vec::new(),
        },
    )
    .unwrap();
    let f = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.follow())
    };
    c.execute("INSERT INTO t VALUES (2)", &[]).unwrap();
    let last = u64::from(pdb.engine().visible());
    let started = std::time::Instant::now();
    while r.state().applied < last {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            r.state()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(primary.slots()[0].peer.as_deref(), Some("127.0.0.1"));
    // A member asking the primary's server (as a cluster's would) over
    // TLS is answered: a witness of its own here, asked by another.
    let wdb = Database::open(d.join("w").join("db"), Options::default()).unwrap();
    let witness = Member::open(
        &d.join("w"),
        ClusterConfig {
            name: "w".into(),
            peers: Vec::new(),
            lease: std::time::Duration::from_millis(500),
        },
        None,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let waddr = listener.local_addr().unwrap();
    let config = nucleus_server::Config {
        cluster: Some(Arc::clone(&witness)),
        ..nucleus_server::Config::default()
    }
    .with_tls(Arc::new(server_tls()));
    let kv: Arc<dyn Kv> = Arc::new(wdb);
    std::thread::spawn(move || nucleus_server::serve(listener, kv, config));
    let asker = Member::open(
        &d.join("p"),
        ClusterConfig {
            name: "p".into(),
            peers: vec![(
                "w".into(),
                Config {
                    host: "localhost".into(),
                    port: waddr.port(),
                    password: None,
                    tls: Some(member_tls()),
                    ..Config::default()
                },
            )],
            lease: std::time::Duration::from_millis(500),
        },
        Some(pdb.clone()),
    )
    .unwrap();
    asker.attach(Some(Arc::clone(&primary)), None);
    let run = Arc::clone(&asker);
    std::thread::spawn(move || run.run());
    let started = std::time::Instant::now();
    while asker.members()[1].answered_at.is_none() {
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    asker.stop();
    r.stop();
    f.join().unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A TLS connection idle after its queries is not taken for one its server
/// ended (`Client::hung_up`, what a pool asks before it lends one): what
/// TLS sends after the handshake (TLS 1.3's session tickets) is read with
/// the login, nothing left on the socket.  (One its server ended:
/// `crates/client/tests/pool.rs`, through a proxy.)
#[test]
fn an_idle_tls_connection_is_not_taken_for_ended() {
    let (ca, chain, key) = certificates();
    let addr = start(Some(
        ServerTls::from_pem(chain.as_bytes(), key.as_bytes()).unwrap(),
    ));
    let tls = ClientTls::with_ca_pem(ca.as_bytes()).unwrap();
    let mut c = connect(addr, "localhost", Some(tls.clone())).unwrap();
    assert!(!c.hung_up(), "right after the login");
    c.rows("SELECT 1", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!c.hung_up(), "idle after a query");
    c.rows("SELECT 2", &[]).unwrap();
    assert!(!c.hung_up(), "idle after another");
}

/// A statement whose client went away is stopped over TLS too
/// (`Config::client_check`, gh #68): looked for on the socket under it.
#[test]
fn a_statement_stops_when_its_client_is_gone() {
    use std::net::{Shutdown, TcpStream};
    use std::time::{Duration, Instant};

    let (ca, chain, key) = certificates();
    let addr = start(Some(
        ServerTls::from_pem(chain.as_bytes(), key.as_bytes()).unwrap(),
    ));
    let tls = ClientTls::with_ca_pem(ca.as_bytes()).unwrap();
    let mut watching = connect(addr, "localhost", Some(tls.clone())).unwrap();
    watching.execute("CREATE TABLE t (id int)", &[]).unwrap();
    // A way between, to cut the server's end of.
    let between = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = between.local_addr().unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (client, _) = between.accept().unwrap();
        let server = TcpStream::connect(addr).unwrap();
        tell.send(server.try_clone().unwrap()).unwrap();
        for (mut from, mut to) in [
            (client.try_clone().unwrap(), server.try_clone().unwrap()),
            (server, client),
        ] {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Both);
            });
        }
    });
    let mut c = connect(at, "localhost", Some(tls)).unwrap();
    let running = std::thread::spawn(move || {
        c.execute(
            "INSERT INTO t SELECT count(*)::int FROM generate_series(1, 100000000000)",
            &[],
        )
        .map(|_| ())
    });
    let mut count = |of: &str| {
        let sql = format!("SELECT count(*) FROM {of}");
        match watching.rows(&sql, &[]).unwrap()[0][0] {
            Value::Int(n) => n,
            ref v => panic!("{v:?}"),
        }
    };
    // Looked for each second by default: still there after two looks.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(count("nc_catalog.sessions"), 2);
    told.recv().unwrap().shutdown(Shutdown::Both).unwrap();
    assert!(running.join().unwrap().is_err());
    let t0 = Instant::now();
    while count("nc_catalog.sessions") != 1 {
        assert!(t0.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(count("t"), 0);
}
