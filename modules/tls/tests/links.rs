// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A server speaking to another (PLAN.md §M30 A13, `Config::strict`), tried
//! as an attacker would: one who listens, one who stands between — with a
//! certificate of their own, or even the server's stolen key —, and one
//! who talks the two down to something weaker.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use nucleus_client::{Client, Config, Error, Tls};
use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_tls::{ClientTls, ServerTls};

struct Ca {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

/// A certificate's PEM, its DER, its key's PEM.
type Signed = (String, Vec<u8>, String);

impl Ca {
    fn new() -> Ca {
        let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        Ca {
            cert: p.self_signed(&key).unwrap(),
            key,
        }
    }

    fn sign(&self, name: &str, with: impl Fn(&mut rcgen::CertificateParams)) -> Signed {
        let mut p = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        p.distinguished_name.push(rcgen::DnType::CommonName, name);
        with(&mut p);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = p.signed_by(&key, &self.cert, &self.key).unwrap();
        (cert.pem(), cert.der().to_vec(), key.serialize_pem())
    }

    fn checked(&self) -> ClientTls {
        ClientTls::with_ca_pem(self.cert.pem().as_bytes())
            .unwrap()
            .latest_only()
            .unwrap()
    }
}

fn tls_of(s: &Signed) -> ServerTls {
    ServerTls::from_pem(s.0.as_bytes(), s.2.as_bytes()).unwrap()
}

fn start(config: nucleus_server::Config) -> SocketAddr {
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
    std::thread::spawn(move || nucleus_server::serve(listener, db, config));
    addr
}

fn over(tls: ServerTls) -> SocketAddr {
    start(nucleus_server::Config::default().with_tls(Arc::new(tls)))
}

fn link(port: u16, tls: Option<ClientTls>) -> Config {
    Config {
        host: "localhost".into(),
        port,
        tls: tls.map(|t| Arc::new(t) as Arc<dyn Tls>),
        read_timeout: Some(std::time::Duration::from_secs(20)),
        strict: true,
        ..Config::default()
    }
}

fn insecure(c: Config) -> String {
    match Client::connect(c) {
        Err(Error::Insecure(m)) => m,
        other => panic!("{:?}", other.err()),
    }
}

/// Carries each connection to `to`; `seen` keeps every byte.
fn listens_in(to: SocketAddr, seen: Arc<Mutex<Vec<u8>>>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for a in l.incoming() {
            let (a, b) = (a.unwrap(), TcpStream::connect(to).unwrap());
            for (mut from, mut into) in [
                (a.try_clone().unwrap(), b.try_clone().unwrap()),
                (b.try_clone().unwrap(), a.try_clone().unwrap()),
            ] {
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    let mut buf = [0; 16 << 10];
                    while let Ok(n @ 1..) = from.read(&mut buf) {
                        seen.lock().unwrap().extend_from_slice(&buf[..n]);
                        if into.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = into.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
    port
}

/// Stands between: ends the client's TLS with `shown`, a certificate and
/// its key, opens its own to the server, and hands on the login's messages,
/// the server's list of mechanisms as `offer` makes it.
fn stands_between(to: SocketAddr, shown: ServerTls, offer: fn(&str) -> String) -> u16 {
    use nucleus_server::Tls as _;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    fn message(s: &mut dyn nucleus_client::Stream) -> std::io::Result<Vec<u8>> {
        let mut m = vec![0; 5];
        s.read_exact(&mut m)?;
        let n = u32::from_le_bytes(m[1..5].try_into().unwrap()) as usize;
        m.resize(5 + n, 0);
        s.read_exact(&mut m[5..])?;
        Ok(m)
    }
    std::thread::spawn(move || {
        for a in l.incoming() {
            // (A client that finds the certificate wrong is gone here.)
            let Ok(a) = shown.accept(a.unwrap()) else {
                continue;
            };
            let mut a: Box<dyn nucleus_client::Stream> = Box::new(a.stream);
            let mut b = ClientTls::without_verification()
                .connect(TcpStream::connect(to).unwrap(), "localhost")
                .unwrap()
                .stream;
            let mut first = true;
            // A message of the client's, then one of the server's.
            while let Ok(m) = message(&mut *a) {
                b.write_all(&m).unwrap();
                b.flush().unwrap();
                let Ok(mut m) = message(&mut *b) else { break };
                if std::mem::take(&mut first) && m[0] == b'A' {
                    let text = offer(std::str::from_utf8(&m[9..]).unwrap());
                    m.truncate(1);
                    m.extend((4 + text.len() as u32).to_le_bytes());
                    m.extend((text.len() as u32).to_le_bytes());
                    m.extend(text.as_bytes());
                }
                if a.write_all(&m).is_err() || a.flush().is_err() {
                    break;
                }
            }
        }
    });
    port
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn who_listens_learns_nothing() {
    let ca = Ca::new();
    let to = over(tls_of(&ca.sign("localhost", |_| {})));
    let run = |tls: Option<ClientTls>| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let port = listens_in(to, Arc::clone(&seen));
        let mut c = Client::connect(link(port, tls)).unwrap();
        let rows = c.rows("SELECT 'very-' || 'secret-value'", &[]).unwrap();
        assert_eq!(rows[0][0], nucleus_client::Value::from("very-secret-value"));
        drop(c);
        let seen = seen.lock().unwrap();
        let has = |w: &[u8]| seen.windows(w.len()).any(|x| x == w);
        (has(b"very-secret-value"), has(b"SELECT"), has(b"nucleus"))
    };
    // (In the clear, on this machine, all of it: the test sees.)
    assert_eq!(run(None), (true, true, true));
    assert_eq!(run(Some(ca.checked())), (false, false, false));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn nothing_is_said_where_it_would_not_be_safe() {
    // Another machine without TLS (an address of nobody's, RFC 5737: it is
    // refused before it is called).
    let mut c = link(20035, None);
    c.host = "192.0.2.1".into();
    assert!(insecure(c).contains("not be encrypted"));
    // TLS that would take any certificate.
    let c = link(1, Some(ClientTls::without_verification()));
    assert!(insecure(c).contains("not be checked"));
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn another_certificate_is_refused() {
    let ca = Ca::new();
    let good = ca.sign("localhost", |_| {});
    let refused = |served: &Signed, tls: ClientTls| {
        let at = over(tls_of(served));
        assert!(matches!(
            Client::connect(link(at.port(), Some(tls))),
            Err(Error::Io(_))
        ));
    };
    // Another's name, another issuer, out of its time.
    refused(&ca.sign("elsewhere", |_| {}), ca.checked());
    refused(&Ca::new().sign("localhost", |_| {}), ca.checked());
    refused(
        &ca.sign("localhost", |p| {
            p.not_before = rcgen::date_time_ymd(2020, 1, 1);
            p.not_after = rcgen::date_time_ymd(2021, 1, 1);
        }),
        ca.checked(),
    );
    refused(&good, ClientTls::new().latest_only().unwrap());
    // Held to one: that one, whoever issued it, and no other.
    let pin = |s: &Signed| {
        let hash = nucleus_crypto::sha256(&s.1);
        ClientTls::pinned(hash).latest_only().unwrap()
    };
    let at = over(tls_of(&good));
    Client::connect(link(at.port(), Some(pin(&good)))).unwrap();
    Client::connect(link(at.port(), Some(ca.checked()))).unwrap();
    refused(&good, pin(&ca.sign("localhost", |_| {})));
}

/// Even with the server's own certificate and key, stolen, a login handed
/// on is worth nothing: it is bound to the session it was made in.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_login_cannot_be_handed_on() {
    let ca = Ca::new();
    let good = ca.sign("localhost", |_| {});
    let to = over(tls_of(&good));
    let through = |offer: fn(&str) -> String| {
        let port = stands_between(to, tls_of(&good), offer);
        Client::connect(link(port, Some(ca.checked()))).err()
    };
    // As it is: the proof is another session's.
    assert!(matches!(through(str::to_string), Some(Error::Server(_))));
    // The session's binding taken out of the offer, the certificate's left:
    // the server is told it could have been.
    let e = through(|o| o.replace(&format!(" {}", nucleus_crypto::EXPORTER), ""));
    assert!(matches!(e, Some(Error::Server(_))), "{e:?}");
    // Both taken out: nothing is sent.
    let e = through(|_| "SCRAM-SHA-256".into());
    assert!(matches!(e, Some(Error::Insecure(_))), "{e:?}");
    // The password itself asked for.
    let e = through(|_| "PLAIN".into());
    assert!(matches!(e, Some(Error::Insecure(_))), "{e:?}");
}

/// A server of TLS 1.2 alone.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn nothing_older_than_tls_1_3() {
    use rustls::pki_types::pem::PemObject;
    let ca = Ca::new();
    let good = ca.sign("localhost", |_| {});
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![good.1.clone().into()],
                rustls::pki_types::PrivateKeyDer::from_pem_slice(good.2.as_bytes()).unwrap(),
            )
            .unwrap(),
    );
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let c = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut s = rustls::StreamOwned::new(c, s.unwrap());
            let _ = s.read(&mut [0; 64]);
        }
    });
    let e = Client::connect(link(port, Some(ca.checked()))).err();
    assert!(matches!(e, Some(Error::Io(_))), "{e:?}");
    // TLS that would speak 1.2: found out before Hello.
    let any = ClientTls::with_ca_pem(ca.cert.pem().as_bytes()).unwrap();
    assert!(insecure(link(port, Some(any))).contains("TLS 1.3"));
}

/// Servers that know each other by certificate: the login alone does not
/// make one, nor a client's certificate; and a server's logs nobody in.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn a_member_shows_its_certificate() {
    let (servers, clients) = (Ca::new(), Ca::new());
    let tls = tls_of(&servers.sign("localhost", |_| {}))
        .accepting_client_certificates(clients.cert.pem().as_bytes())
        .unwrap()
        .accepting_peers(servers.cert.pem().as_bytes())
        .unwrap();
    let at = start(
        nucleus_server::Config {
            known_peers: true,
            ..nucleus_server::Config::default()
        }
        .with_tls(Arc::new(tls)),
    );
    let ask = |shown: Option<&Signed>, password: Option<&str>| {
        let mut tls = servers.checked();
        if let Some(s) = shown {
            tls = tls
                .with_client_certificate(s.0.as_bytes(), s.2.as_bytes())
                .unwrap();
        }
        let mut c = Client::connect(Config {
            password: password.map(str::to_string),
            ..link(at.port(), Some(tls))
        })?;
        c.kv(&nucleus_client::kv::Op::Ping, 0).map(|_| ())
    };
    let code = |r: Result<(), Error>| match r {
        Err(Error::Server(e)) => e.code,
        other => panic!("{other:?}"),
    };
    let member = servers.sign("nucleus", |_| {});
    let client = clients.sign("nucleus", |_| {});
    // Past the check: there are no ranges here.
    assert_eq!(code(ask(Some(&member), Some("nucleus"))), "55000");
    assert_eq!(code(ask(None, Some("nucleus"))), "42501");
    assert_eq!(code(ask(Some(&client), None)), "42501");
    assert_eq!(code(ask(Some(&member), None)), "28P01");
    // One of nobody's here is refused by TLS.
    let stranger = Ca::new().sign("nucleus", |_| {});
    let e = ask(Some(&stranger), Some("nucleus")).err();
    assert!(
        matches!(e, Some(Error::Io(_) | Error::Protocol(_))),
        "{e:?}"
    );
}

/// Keys safe from a quantum computer with who has them, and what every
/// client begins with taken: no second round trip for another group of
/// keys, which rustls asks for on its own where it has P-384.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
fn the_first_keys_offered_are_taken() {
    let ca = Ca::new();
    let at = start(
        nucleus_server::Config::default().with_tls(Arc::new(tls_of(&ca.sign("localhost", |_| {})))),
    );
    use rustls::NamedGroup;
    use rustls::crypto::aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.cert.der().clone()).unwrap();
    let agreed = |groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>| {
        let provider = rustls::crypto::CryptoProvider {
            kx_groups: groups,
            ..rustls::crypto::aws_lc_rs::default_provider()
        };
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        let mut c =
            rustls::ClientConnection::new(Arc::new(config), "localhost".try_into().unwrap())
                .unwrap();
        let mut tcp = std::net::TcpStream::connect(("localhost", at.port())).unwrap();
        while c.is_handshaking() {
            c.complete_io(&mut tcp).unwrap();
        }
        (
            c.negotiated_key_exchange_group().unwrap().name(),
            c.handshake_kind().unwrap(),
        )
    };
    let full = rustls::HandshakeKind::Full;
    for (offered, group, kind) in [
        (
            vec![X25519MLKEM768, X25519, SECP256R1],
            NamedGroup::X25519MLKEM768,
            full,
        ),
        (vec![X25519MLKEM768], NamedGroup::X25519MLKEM768, full),
        (vec![X25519, SECP256R1, SECP384R1], NamedGroup::X25519, full),
        (vec![SECP256R1], NamedGroup::secp256r1, full),
    ] {
        assert_eq!(agreed(offered.clone()), (group, kind), "{offered:?}");
    }
    // nucleus's own client, and what the administrator sees of it.
    let mut c = Client::connect(link(at.port(), Some(ca.checked()))).unwrap();
    let r = c
        .query(
            "SELECT key_agreement FROM nc_catalog.sessions WHERE tls",
            &[],
            nucleus_client::Format::Text,
        )
        .unwrap();
    assert!(format!("{r:?}").contains("X25519MLKEM768"), "{r:?}");
}
