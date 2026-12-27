// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A session logged in at once for one request carried over HTTP
//! (PLAN.md §M16.6b W2, `Exchange::logged_in`): a password only over TLS
//! or from this machine, a bearer token through the server's `Bearer`,
//! nothing only where the server asks for nothing — and then the
//! messages after a login, answered without a Welcome.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;
use nucleus_server::{Bearer, Caller, Config, Credential, Exchange, Identity, TlsInfo};

fn database() -> Arc<dyn Kv> {
    let platform = Arc::new(SimPlatform::new(1));
    Arc::new(Database::open_on(platform, Path::new("/db"), Options::default()).unwrap())
}

fn caller(user: &str, credential: Credential, peer: &str, tls: bool) -> Caller {
    Caller {
        user: user.into(),
        database: "nucleus".into(),
        version: nucleus_wire::VERSION,
        client: "test".into(),
        credential,
        peer: Some(peer.parse::<IpAddr>().unwrap()),
        tls: tls.then(|| TlsInfo {
            version: "TLSv1.3".into(),
            cipher: "TLS13_AES_128_GCM_SHA256".into(),
            key_agreement: "X25519MLKEM768".into(),
            client_certificates: Vec::new(),
            client_name: None,
            channel_binding: None,
            peer: false,
            exporter: None,
        }),
        recorded: false,
        front_end: "ncp".into(),
    }
}

/// `Q`: a statement, its rows as text, fetched whole, no parameters.
fn query(sql: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(sql.len() as u32).to_le_bytes());
    body.extend_from_slice(sql.as_bytes());
    body.push(1);
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let mut m = vec![b'Q'];
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(&body);
    m
}

/// The kinds of the messages in `bytes`.
fn kinds(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut at = 0;
    while at < bytes.len() {
        out.push(bytes[at] as char);
        let n = u32::from_le_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
        at += 5 + n;
    }
    out
}

fn has(bytes: &[u8], what: &str) -> bool {
    bytes.windows(what.len()).any(|w| w == what.as_bytes())
}

fn code<T>(r: Result<T, nucleus_sql::Error>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) => e.code,
    }
}

#[test]
fn a_password_over_tls_or_from_this_machine() {
    let kv = database();
    let config = Config::default();
    let login = |peer: &str, password: &str, tls: bool| {
        Exchange::logged_in(
            kv.clone(),
            config.clone(),
            1,
            caller("nucleus", Credential::Password(password.into()), peer, tls),
        )
    };
    // From this machine: taken; and the messages after a login answered,
    // no Welcome first.
    let mut ex = login("127.0.0.1", "nucleus", false).unwrap();
    assert_eq!(ex.version(), Some(nucleus_wire::VERSION));
    let out = ex.feed(&[query("SELECT 'one request'"), query("SELECT 2")].concat());
    assert!(kinds(&out).starts_with('C'), "{}", kinds(&out));
    assert_eq!(kinds(&out).matches('R').count(), 2);
    assert!(has(&out, "one request"));
    assert!(login("::1", "nucleus", false).is_ok());
    // From elsewhere: over TLS only — refused before the password is
    // looked at.
    assert_eq!(code(login("192.0.2.7", "nucleus", false)), "28000");
    assert_eq!(code(login("192.0.2.7", "nucleus", true)), "ok");
    // A wrong one: 28P01, as over a connection.
    assert_eq!(code(login("127.0.0.1", "not it", false)), "28P01");
    // An old protocol version is refused.
    let mut old = caller(
        "nucleus",
        Credential::Password("nucleus".into()),
        "127.0.0.1",
        false,
    );
    old.version = 0;
    assert_eq!(
        code(Exchange::logged_in(kv.clone(), config.clone(), 1, old)),
        "08P01"
    );
    // No proof: refused where the server asks for one, taken where it
    // trusts.
    let none = || caller("nucleus", Credential::Nothing, "127.0.0.1", false);
    assert_eq!(
        code(Exchange::logged_in(kv.clone(), config.clone(), 1, none())),
        "28000"
    );
    assert_eq!(
        code(Exchange::logged_in(kv.clone(), Config::trust(), 1, none())),
        "ok"
    );
}

/// Takes the token `good`: the role `reader`, with a claim.
#[derive(Debug)]
struct Tokens;

impl Bearer for Tokens {
    fn describe(&self) -> String {
        "test tokens".into()
    }
    fn verify(&self, _kv: &dyn Kv, token: &str) -> Result<Identity, String> {
        if token != "good" {
            return Err("not a good token".into());
        }
        Ok(Identity {
            user: "reader".into(),
            roles: Vec::new(),
            claims: [("tenant".to_string(), "7".to_string())].into(),
        })
    }
}

#[test]
fn a_bearer_token_names_the_user() {
    let kv = database();
    let mut admin = Exchange::logged_in(
        kv.clone(),
        Config::default(),
        1,
        caller(
            "nucleus",
            Credential::Password("nucleus".into()),
            "127.0.0.1",
            false,
        ),
    )
    .unwrap();
    let out = admin.feed(&query("CREATE USER reader"));
    assert!(!kinds(&out).contains('E'), "{}", kinds(&out));
    let with = |config: &Config, token: &str| {
        Exchange::logged_in(
            kv.clone(),
            config.clone(),
            1,
            caller(
                "anyone",
                Credential::Bearer(token.into()),
                "192.0.2.7",
                false,
            ),
        )
    };
    // A server without bearer tokens refuses one.
    assert_eq!(code(with(&Config::default(), "good")), "28000");
    let config = Config {
        bearer: Some(Arc::new(Tokens)),
        ..Config::default()
    };
    assert_eq!(code(with(&config, "bad")), "28000");
    let mut ex = with(&config, "good").unwrap();
    let out = ex.feed(&query(
        "SELECT current_user || '/' || current_setting('nucleus.claims.tenant')",
    ));
    assert!(has(&out, "reader/7"), "{}", kinds(&out));
}

/// Takes `alice`'s password `from-the-directory`.
#[derive(Debug)]
struct People;

impl nucleus_server::Directory for People {
    fn describe(&self) -> String {
        "test directory".into()
    }
    fn check(&self, user: &str, password: &str) -> Result<bool, String> {
        Ok(user == "alice" && password == "from-the-directory")
    }
}

#[test]
fn a_directory_password_only_over_tls() {
    let kv = database();
    let config = Config {
        directory: Some(Arc::new(People)),
        ..Config::default()
    };
    let mut admin = Exchange::logged_in(
        kv.clone(),
        config.clone(),
        1,
        caller(
            "nucleus",
            Credential::Password("nucleus".into()),
            "127.0.0.1",
            false,
        ),
    )
    .unwrap();
    let out = admin.feed(&query("CREATE USER alice"));
    assert!(!kinds(&out).contains('E'), "{}", kinds(&out));
    let login = |password: &str, tls: bool| {
        code(Exchange::logged_in(
            kv.clone(),
            config.clone(),
            1,
            caller(
                "alice",
                Credential::Password(password.into()),
                "127.0.0.1",
                tls,
            ),
        ))
    };
    // A directory's password goes on only over TLS, even from this
    // machine — as over a connection (PLAIN).
    assert_eq!(login("from-the-directory", false), "28P01");
    assert_eq!(login("from-the-directory", true), "ok");
    assert_eq!(login("wrong", true), "28P01");
}
