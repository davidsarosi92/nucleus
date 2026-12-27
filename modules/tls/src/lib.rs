// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! TLS for nucleus (PLAN.md §M14.25), over [rustls]: a module, so the core
//! carries no TLS library.
//!
//! - [`ServerTls`] — `nucleus_server::Tls`, for [`nucleus_server::Config`]'s
//!   `tls`: the front ends offer it to clients that ask (`ncp` by starting
//!   a handshake, PostgreSQL's protocol by `SSLRequest`).
//! - [`ClientTls`] — `nucleus_client::Tls`, for the Rust client's `Config`:
//!   `nucleus-tls-client`'s, re-exported (MIT, as the client is: a program
//!   needs that crate alone to reach a server over TLS).
//!
//! TLS 1.2 and 1.3, with rustls's safe defaults and ring's cryptography.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::ClientCertVerifier;

pub use nucleus_tls_client::ClientTls;
use nucleus_tls_client::der;
use nucleus_tls_client::support::{
    certificates, exporter, handshake, invalid, private_key, provider, read, roots,
};

// ----------------------------------------------------------------- server

/// The server side: a certificate chain and its key, and — optionally —
/// the CA whose client certificates it accepts.
#[derive(Clone)]
pub struct ServerTls {
    chain: Vec<CertificateDer<'static>>,
    key: Arc<PrivateKeyDer<'static>>,
    client_roots: Option<Arc<rustls::RootCertStore>>,
    /// The CA of the servers that speak to this one.
    peer_roots: Option<Arc<rustls::RootCertStore>>,
    /// What tells whose of the two a certificate is, where there are both.
    tell: Option<Tell>,
    config: Arc<rustls::ServerConfig>,
    /// SCRAM's channel binding for this certificate.
    end_point: Option<Vec<u8>>,
    /// The configurations offering application protocols (ALPN), by the
    /// protocols offered: made at their first use.
    offering: Arc<Mutex<Vec<Offering>>>,
}

/// The clients' CA (if any) and the peers', each by itself.
#[derive(Clone)]
struct Tell {
    client: Option<Arc<dyn ClientCertVerifier>>,
    peer: Arc<dyn ClientCertVerifier>,
}

/// A configuration offering `.0` (ALPN).
type Offering = (Vec<Vec<u8>>, Arc<rustls::ServerConfig>);

impl std::fmt::Debug for ServerTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerTls")
            .field("certificates", &self.chain.len())
            .field("client_certificates", &self.client_roots.is_some())
            .finish_non_exhaustive()
    }
}

impl ServerTls {
    /// From PEM: the certificate chain (the server's own first) and its
    /// private key (PKCS #8, PKCS #1 or SEC1).
    pub fn from_pem(chain: &[u8], key: &[u8]) -> io::Result<Self> {
        Self::build(
            certificates(chain)?,
            Arc::new(private_key(key)?),
            None,
            None,
        )
    }

    /// From PEM files.
    pub fn from_pem_files(chain: &Path, key: &Path) -> io::Result<Self> {
        Self::from_pem(&read(chain)?, &read(key)?)
    }

    /// The same, also asking clients for a certificate of the CA in `pem`:
    /// one is not required, but one that is sent must verify, and its
    /// subject's common name is [`nucleus_server::TlsInfo::client_name`].
    pub fn accepting_client_certificates(self, pem: &[u8]) -> io::Result<Self> {
        let roots = Some(Arc::new(roots(pem)?));
        Self::build(self.chain, self.key, roots, self.peer_roots)
    }

    /// The same, also knowing the other servers of its cluster, and its
    /// replicas, by a certificate of the CA in `pem`
    /// ([`nucleus_server::TlsInfo::peer`]).  That certificate logs nobody
    /// in.
    pub fn accepting_peers(self, pem: &[u8]) -> io::Result<Self> {
        let peers = Some(Arc::new(roots(pem)?));
        Self::build(self.chain, self.key, self.client_roots, peers)
    }

    /// The same, the CA from a file.
    pub fn accepting_peers_file(self, path: &Path) -> io::Result<Self> {
        self.accepting_peers(&read(path)?)
    }

    /// The same, the CA from a file.
    pub fn accepting_client_certificates_file(self, path: &Path) -> io::Result<Self> {
        self.accepting_client_certificates(&read(path)?)
    }

    fn build(
        chain: Vec<CertificateDer<'static>>,
        key: Arc<PrivateKeyDer<'static>>,
        client_roots: Option<Arc<rustls::RootCertStore>>,
        peer_roots: Option<Arc<rustls::RootCertStore>>,
    ) -> io::Result<Self> {
        // The certificates of either are taken; whose one is, told after.
        let mut all = rustls::RootCertStore::empty();
        for r in [&client_roots, &peer_roots].into_iter().flatten() {
            all.extend(r.roots.iter().cloned());
        }
        let verifier = |r: Arc<rustls::RootCertStore>| {
            rustls::server::WebPkiClientVerifier::builder_with_provider(r, provider())
                .allow_unauthenticated()
                .build()
                .map_err(invalid)
        };
        let tell = match &peer_roots {
            None => None,
            Some(p) => Some(Tell {
                client: client_roots.clone().map(verifier).transpose()?,
                peer: verifier(Arc::clone(p))?,
            }),
        };
        let builder = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(invalid)?;
        let builder = match all.is_empty() {
            false => builder.with_client_cert_verifier(verifier(Arc::new(all))?),
            true => builder.with_no_client_auth(),
        };
        let config = builder
            .with_single_cert(chain.clone(), key.clone_key())
            .map_err(invalid)?;
        Ok(ServerTls {
            end_point: der::server_end_point(&chain[0]),
            chain,
            key,
            client_roots,
            peer_roots,
            tell,
            config: Arc::new(config),
            offering: Arc::default(),
        })
    }
}

fn version_name(v: Option<rustls::ProtocolVersion>) -> String {
    match v {
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3".into(),
        Some(rustls::ProtocolVersion::TLSv1_2) => "TLSv1.2".into(),
        Some(v) => format!("{v:?}"),
        None => String::new(),
    }
}

impl ServerTls {
    /// The configuration offering `protocols`.
    fn offering(&self, protocols: &[&[u8]]) -> Arc<rustls::ServerConfig> {
        let mut made = self.offering.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, c)) = made.iter().find(|(p, _)| p.iter().eq(protocols.iter())) {
            return Arc::clone(c);
        }
        let mut config = (*self.config).clone();
        config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
        let config = Arc::new(config);
        made.push((config.alpn_protocols.clone(), Arc::clone(&config)));
        config
    }

    fn accept_with(
        &self,
        config: Arc<rustls::ServerConfig>,
        tcp: TcpStream,
    ) -> io::Result<(nucleus_server::Secured, Option<Vec<u8>>)> {
        let conn = rustls::ServerConnection::new(config).map_err(invalid)?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        handshake(&mut s)?;
        let protocol = s.conn.alpn_protocol().map(|p| p.to_vec());
        // A certificate is there only if it verified (rustls refuses the
        // handshake otherwise).
        let client_certificates: Vec<Vec<u8>> = s
            .conn
            .peer_certificates()
            .map(|c| c.iter().map(|d| d.to_vec()).collect())
            .unwrap_or_default();
        let of = |v: &Arc<dyn ClientCertVerifier>| {
            s.conn.peer_certificates().is_some_and(|c| {
                c.split_first().is_some_and(|(own, rest)| {
                    v.verify_client_cert(own, rest, UnixTime::now()).is_ok()
                })
            })
        };
        let (client, peer) = match &self.tell {
            None => (true, false),
            Some(t) => (t.client.as_ref().is_some_and(of), of(&t.peer)),
        };
        let info = nucleus_server::TlsInfo {
            version: version_name(s.conn.protocol_version()),
            cipher: s
                .conn
                .negotiated_cipher_suite()
                .and_then(|c| c.suite().as_str())
                .unwrap_or_default()
                .to_string(),
            key_agreement: s
                .conn
                .negotiated_key_exchange_group()
                .map(|g| format!("{:?}", g.name()))
                .unwrap_or_default(),
            client_name: client_certificates
                .first()
                .filter(|_| client)
                .and_then(|c| der::common_name(c)),
            client_certificates,
            peer,
            channel_binding: self.end_point.clone(),
            exporter: exporter(&s.conn),
        };
        let pending = Arc::<AtomicBool>::default();
        Ok((
            nucleus_server::Secured {
                stream: Box::new(Telling {
                    stream: s,
                    pending: Arc::clone(&pending),
                }),
                info,
                pending,
            },
            protocol,
        ))
    }
}

/// A TLS stream that tells what it holds decrypted
/// ([`Secured::pending`](nucleus_server::Secured::pending)).
struct Telling {
    stream: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    pending: Arc<AtomicBool>,
}

impl Read for Telling {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(buf)?;
        let left = self.stream.conn.process_new_packets();
        let left = left.is_ok_and(|s| s.plaintext_bytes_to_read() > 0);
        self.pending.store(left, Ordering::Relaxed);
        Ok(n)
    }
}

impl Write for Telling {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl nucleus_server::Tls for ServerTls {
    fn accept(&self, tcp: TcpStream) -> io::Result<nucleus_server::Secured> {
        Ok(self.accept_with(Arc::clone(&self.config), tcp)?.0)
    }

    fn accept_offering(
        &self,
        tcp: TcpStream,
        protocols: &[&[u8]],
    ) -> io::Result<(nucleus_server::Secured, Option<Vec<u8>>)> {
        self.accept_with(self.offering(protocols), tcp)
    }
}
