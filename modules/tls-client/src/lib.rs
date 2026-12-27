// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! TLS for nucleus's Rust client (nucleus PLAN.md §M14.25), over
//! [rustls]: [`ClientTls`] is `nucleus_client::Tls`, for the client's
//! `Config::tls` — the server's certificate checked against Mozilla's
//! roots ([`ClientTls::new`]) or a CA of one's own
//! ([`ClientTls::with_ca_pem`]), or not at all
//! ([`ClientTls::without_verification`]: encrypted, not authenticated);
//! a client certificate shown with
//! [`ClientTls::with_client_certificate`].
//!
//! MIT, as the client is: a program reaching a nucleus server over TLS
//! carries none of the database's code (the server's side is
//! `nucleus-tls`, built on this).  TLS 1.2 and 1.3, with rustls's safe
//! defaults and AWS-LC's cryptography, post-quantum key agreement
//! (X25519MLKEM768) with whoever has it.

use std::io;
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

use support::{certificates, exporter, handshake, invalid, private_key, provider, read, roots};

/// What the server's side (`nucleus-tls`) shares with the client's: PEM
/// reading and the handshake.  Not an API of its own.
#[doc(hidden)]
pub mod support {
    use std::io;
    use std::path::Path;
    use std::sync::Arc;

    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    /// AWS-LC's provider: TLS 1.2 and 1.3, the keys agreed on by
    /// X25519MLKEM768 wherever both ends have it: X25519 beside ML-KEM-768
    /// (FIPS 203), safe as long as either is, so that what is recorded today
    /// is not read once a quantum computer breaks X25519.  Which group is
    /// taken is part of what both ends sign: nobody between them takes the
    /// better one away unseen.
    ///
    /// X25519 and P-256 are for who has no more (a client sends its X25519
    /// key along, no round trip lost).  P-384 is left out: from 0.23.47 on a
    /// rustls server that has it asks for it before X25519 whatever its
    /// order says, which costs another round trip and six times the work.
    pub fn provider() -> Arc<CryptoProvider> {
        use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
        Arc::new(CryptoProvider {
            kx_groups: vec![
                kx_group::X25519MLKEM768,
                kx_group::X25519,
                kx_group::SECP256R1,
            ],
            ..default_provider()
        })
    }

    /// A TLS 1.3 session's `tls-exporter` value (RFC 9266), else `None`.
    pub fn exporter<S>(conn: &rustls::ConnectionCommon<S>) -> Option<Vec<u8>> {
        if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
            return None;
        }
        conn.export_keying_material(vec![0; 32], nucleus_client::EXPORTER_LABEL, Some(b""))
            .ok()
    }

    pub fn invalid(what: impl std::fmt::Display) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, what.to_string())
    }

    pub fn certificates(pem: &[u8]) -> io::Result<Vec<CertificateDer<'static>>> {
        let certs = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| invalid(format!("bad certificate PEM: {e}")))?;
        if certs.is_empty() {
            return Err(invalid("no certificate in the PEM"));
        }
        Ok(certs)
    }

    pub fn read(path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    }

    /// Runs a handshake to its end, so a failure shows here and not at the
    /// first message.
    pub fn handshake<C, D, S>(s: &mut rustls::StreamOwned<C, S>) -> io::Result<()>
    where
        S: io::Read + io::Write,
        C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
        D: rustls::SideData,
    {
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock)?;
        }
        Ok(())
    }

    pub fn roots(pem: &[u8]) -> io::Result<rustls::RootCertStore> {
        let mut roots = rustls::RootCertStore::empty();
        for c in certificates(pem)? {
            roots
                .add(c)
                .map_err(|e| invalid(format!("bad CA certificate: {e}")))?;
        }
        Ok(roots)
    }

    pub fn private_key(pem: &[u8]) -> io::Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::from_pem_slice(pem).map_err(|e| invalid(format!("bad private key PEM: {e}")))
    }
}

/// The client side: how it checks the server, and — optionally — the
/// certificate it shows.
#[derive(Clone)]
pub struct ClientTls {
    check: Check,
    /// TLS 1.3 alone.
    latest: bool,
    identity: Option<(Vec<CertificateDer<'static>>, Arc<PrivateKeyDer<'static>>)>,
    config: Arc<rustls::ClientConfig>,
}

static LATEST: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// How the server's certificate is checked.
#[derive(Clone)]
enum Check {
    /// Issued under one of these, for the host connected to, in its time.
    Roots(Arc<rustls::RootCertStore>),
    /// The one certificate whose SHA-256 this is, whatever it says.
    Pinned([u8; 32]),
    /// Not at all.
    None,
}

impl std::fmt::Debug for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Check::Roots(_) => "issuer and name",
            Check::Pinned(_) => "pinned",
            Check::None => "none",
        })
    }
}

impl std::fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientTls")
            .field("check", &self.check)
            .field("latest", &self.latest)
            .field("certificate", &self.identity.is_some())
            .finish_non_exhaustive()
    }
}

impl ClientTls {
    /// Checks the server's certificate against Mozilla's root certificates,
    /// and that it names the host connected to.
    pub fn new() -> Self {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Self::build(Check::Roots(Arc::new(roots)), None, false).expect("the safe defaults")
    }

    /// Checks the server's certificate against the CA certificates in
    /// `pem` (and the host name).
    pub fn with_ca_pem(pem: &[u8]) -> io::Result<Self> {
        Self::build(Check::Roots(Arc::new(roots(pem)?)), None, false)
    }

    /// The same, from a file.
    pub fn with_ca_file(path: &Path) -> io::Result<Self> {
        Self::with_ca_pem(&read(path)?)
    }

    /// Encrypts without checking who the server is: anyone in the middle
    /// can pose as it.  For tests and networks one trusts anyway.
    pub fn without_verification() -> Self {
        Self::build(Check::None, None, false).expect("the safe defaults")
    }

    /// Takes the server whose certificate's SHA-256 is `sha256` (`openssl
    /// x509 -noout -fingerprint -sha256`) and no other: for one that
    /// signed its certificate itself.  Its name and time are not looked at.
    pub fn pinned(sha256: [u8; 32]) -> Self {
        Self::build(Check::Pinned(sha256), None, false).expect("the safe defaults")
    }

    /// The same over TLS 1.3 alone: keys agreed on for this connection and
    /// gone after it, and nothing older to be talked down to.
    pub fn latest_only(self) -> io::Result<Self> {
        Self::build(self.check, self.identity, true)
    }

    /// The same, showing the server a certificate (PEM: the chain, the
    /// client's own first, and its private key) — mutual TLS; a server
    /// that accepts it logs its common name in without a password.
    pub fn with_client_certificate(self, chain: &[u8], key: &[u8]) -> io::Result<Self> {
        Self::build(
            self.check,
            Some((certificates(chain)?, Arc::new(private_key(key)?))),
            self.latest,
        )
    }

    /// The same, from files.
    pub fn with_client_certificate_files(self, chain: &Path, key: &Path) -> io::Result<Self> {
        self.with_client_certificate(&read(chain)?, &read(key)?)
    }

    fn build(
        check: Check,
        identity: Option<(Vec<CertificateDer<'static>>, Arc<PrivateKeyDer<'static>>)>,
        latest: bool,
    ) -> io::Result<Self> {
        let p = provider();
        let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&p))
            .with_protocol_versions(match latest {
                true => LATEST,
                false => rustls::DEFAULT_VERSIONS,
            })
            .map_err(invalid)?;
        let builder = match &check {
            Check::Roots(r) => builder.with_root_certificates(Arc::clone(r)),
            Check::Pinned(_) | Check::None => {
                let pin = match check {
                    Check::Pinned(h) => Some(h),
                    _ => None,
                };
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(ByHash { pin, provider: p }))
            }
        };
        let config = match &identity {
            Some((chain, key)) => builder
                .with_client_auth_cert(chain.clone(), key.clone_key())
                .map_err(invalid)?,
            None => builder.with_no_client_auth(),
        };
        Ok(ClientTls {
            check,
            latest,
            identity,
            config: Arc::new(config),
        })
    }
}

impl Default for ClientTls {
    fn default() -> Self {
        Self::new()
    }
}

impl nucleus_client::Tls for ClientTls {
    fn connect(&self, tcp: TcpStream, host: &str) -> io::Result<nucleus_client::Secured> {
        self.over(Box::new(tcp), host, &[])
    }

    fn over(
        &self,
        io: Box<dyn nucleus_client::Stream>,
        host: &str,
        alpn: &[&[u8]],
    ) -> io::Result<nucleus_client::Secured> {
        let name = ServerName::try_from(host.to_string())
            .map_err(|_| invalid(format!("not a host name: {host}")))?;
        let mut config = Arc::clone(&self.config);
        if !alpn.is_empty() {
            Arc::make_mut(&mut config).alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        }
        let conn = rustls::ClientConnection::new(config, name).map_err(invalid)?;
        let mut s = rustls::StreamOwned::new(conn, io);
        handshake(&mut s)?;
        let channel_binding = s
            .conn
            .peer_certificates()
            .and_then(|c| c.first())
            .and_then(|c| der::server_end_point(c));
        let exporter = exporter(&s.conn);
        Ok(nucleus_client::Secured {
            stream: Box::new(s),
            channel_binding,
            exporter,
        })
    }

    fn checks_server(&self) -> bool {
        !matches!(self.check, Check::None)
    }
}

/// Accepts the one certificate with this SHA-256, or any (`None`); either
/// way the handshake's signatures are checked (so the session key is the
/// certificate holder's, whoever that is).
#[derive(Debug)]
struct ByHash {
    pin: Option<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for ByHash {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if let Some(pin) = &self.pin
            && aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, end_entity).as_ref() != pin
        {
            return Err(rustls::CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let known = &self.provider.signature_verification_algorithms;
        match rustls::crypto::verify_tls12_signature(message, cert, dss, known) {
            Err(e) if of_an_old_version(&e, cert) => {
                by_its_key(known, message, cert, dss.scheme, dss.signature(), false)
            }
            r => r,
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let known = &self.provider.signature_verification_algorithms;
        match rustls::crypto::verify_tls13_signature(message, cert, dss, known) {
            Err(e) if of_an_old_version(&e, cert) => {
                by_its_key(known, message, cert, dss.scheme, dss.signature(), true)
            }
            r => r,
        }
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Whether what failed with `e` is reading the certificate, of a version
/// of X.509 before 3, as the one SQL Server makes for itself is: rustls
/// reads none such.
fn of_an_old_version(e: &rustls::Error, cert: &[u8]) -> bool {
    matches!(e, rustls::Error::InvalidCertificate(_)) && der::version(cert).is_some_and(|v| v < 3)
}

/// Checks a handshake's signature by the key in `cert`, whatever else the
/// certificate says — for who does not go by that anyway ([`ByHash`]).
/// `latest`: TLS 1.3's, where a scheme names its curve.
fn by_its_key(
    known: &rustls::crypto::WebPkiSupportedAlgorithms,
    message: &[u8],
    cert: &[u8],
    scheme: rustls::SignatureScheme,
    signature: &[u8],
    latest: bool,
) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
    use rustls::CertificateError as E;
    let (algorithm, key) = der::public_key(cert).ok_or(E::BadEncoding)?;
    let all = (known.mapping.iter())
        .find(|(s, _)| *s == scheme)
        .map_or(&[][..], |(_, a)| *a);
    all.iter()
        .take(if latest { 1 } else { all.len() })
        .find(|a| a.public_key_alg_id().as_ref() == algorithm)
        .filter(|a| a.verify_signature(key, message, signature).is_ok())
        .map(|_| rustls::client::danger::HandshakeSignatureValid::assertion())
        .ok_or_else(|| E::BadSignature.into())
}

/// Just enough DER to read a certificate's subject common name (and
/// its channel binding).  Not an API of its own.
#[doc(hidden)]
pub mod der {
    /// One element: its tag, its contents, and what follows it.
    fn element(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, rest) = b.split_first()?;
        let (&first, mut rest) = rest.split_first()?;
        let len = if first < 0x80 {
            usize::from(first)
        } else {
            let n = usize::from(first & 0x7f);
            if n == 0 || n > 4 || rest.len() < n {
                return None;
            }
            let (l, r) = rest.split_at(n);
            rest = r;
            l.iter().fold(0usize, |a, &x| (a << 8) | usize::from(x))
        };
        if rest.len() < len {
            return None;
        }
        let (contents, after) = rest.split_at(len);
        Some((tag, contents, after))
    }

    /// The version of X.509 it is of.
    pub(crate) fn version(cert: &[u8]) -> Option<u8> {
        let (SEQUENCE, body, _) = element(cert)? else {
            return None;
        };
        let (SEQUENCE, b, _) = element(body)? else {
            return None;
        };
        let (0xa0, v, _) = element(b)? else {
            return Some(1);
        };
        match element(v)? {
            (0x02, [v], _) => v.checked_add(1),
            _ => None,
        }
    }

    /// The public key: its algorithm (within its `SEQUENCE`) and its bits.
    pub(crate) fn public_key(cert: &[u8]) -> Option<(&[u8], &[u8])> {
        let (SEQUENCE, body, _) = element(cert)? else {
            return None;
        };
        let (SEQUENCE, mut b, _) = element(body)? else {
            return None;
        };
        if let (0xa0, _, after) = element(b)? {
            b = after;
        }
        // The serial number, the signature's algorithm, the issuer, the
        // time, the subject.
        for tag in [0x02, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE] {
            let (t, _, after) = element(b)?;
            b = (t == tag).then_some(after)?;
        }
        let (SEQUENCE, key, _) = element(b)? else {
            return None;
        };
        let (SEQUENCE, algorithm, after) = element(key)? else {
            return None;
        };
        let (0x03, bits, _) = element(after)? else {
            return None;
        };
        // (Whole bytes: none of the last one's bits unused.)
        Some((algorithm, bits.strip_prefix(&[0])?))
    }

    /// RFC 5929's `tls-server-end-point`: the certificate hashed with its
    /// signature's hash (SHA-256 for MD5 and SHA-1); `None` for a signature
    /// that names none (RSASSA-PSS's is in its parameters, Ed25519 has none),
    /// as PostgreSQL has.
    pub fn server_end_point(cert: &[u8]) -> Option<Vec<u8>> {
        let (SEQUENCE, body, _) = element(cert)? else {
            return None;
        };
        let after_tbs = element(body)?.2;
        let (SEQUENCE, algorithm, _) = element(after_tbs)? else {
            return None;
        };
        let (0x06, oid, _) = element(algorithm)? else {
            return None;
        };
        const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
        const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04];
        let hash = match oid {
            [r @ .., last] if r == RSA => match last {
                4 | 5 | 11 => &aws_lc_rs::digest::SHA256,
                12 => &aws_lc_rs::digest::SHA384,
                13 => &aws_lc_rs::digest::SHA512,
                _ => return None,
            },
            [e @ .., 1] if e == ECDSA => &aws_lc_rs::digest::SHA256,
            [e @ .., 3, n] if e == ECDSA => match n {
                2 => &aws_lc_rs::digest::SHA256,
                3 => &aws_lc_rs::digest::SHA384,
                4 => &aws_lc_rs::digest::SHA512,
                _ => return None,
            },
            _ => return None,
        };
        Some(aws_lc_rs::digest::digest(hash, cert).as_ref().to_vec())
    }

    const SEQUENCE: u8 = 0x30;
    const SET: u8 = 0x31;
    /// 2.5.4.3, commonName.
    const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

    /// The subject's (last) common name, if the certificate has one in a
    /// string type.
    pub fn common_name(cert: &[u8]) -> Option<String> {
        let (SEQUENCE, cert, _) = element(cert)? else {
            return None;
        };
        let (SEQUENCE, mut tbs, _) = element(cert)? else {
            return None;
        };
        // [0] version (optional), serial, signature, issuer, validity, subject.
        if tbs.first() == Some(&0xa0) {
            tbs = element(tbs)?.2;
        }
        for _ in 0..4 {
            tbs = element(tbs)?.2;
        }
        let (SEQUENCE, mut name, _) = element(tbs)? else {
            return None;
        };
        let mut found = None;
        while !name.is_empty() {
            let (SET, mut rdn, rest) = element(name)? else {
                return None;
            };
            name = rest;
            while !rdn.is_empty() {
                let (SEQUENCE, atv, rest) = element(rdn)? else {
                    return None;
                };
                rdn = rest;
                let (0x06, oid, value) = element(atv)? else {
                    return None;
                };
                let (tag, text, _) = element(value)?;
                // UTF8String, PrintableString, IA5String, T61String.
                if oid == COMMON_NAME && matches!(tag, 0x0c | 0x13 | 0x16 | 0x14) {
                    found = Some(String::from_utf8(text.to_vec()).ok()?);
                }
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::der;

    fn certificate(alg: &'static rcgen::SignatureAlgorithm, cn: &str) -> Vec<u8> {
        let mut p = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        p.distinguished_name.push(rcgen::DnType::CommonName, cn);
        let key = rcgen::KeyPair::generate_for(alg).unwrap();
        p.self_signed(&key).unwrap().der().to_vec()
    }

    #[test]
    fn common_names() {
        let c = certificate(&rcgen::PKCS_ECDSA_P256_SHA256, "alice");
        assert_eq!(der::common_name(&c).as_deref(), Some("alice"));
        assert_eq!(der::common_name(b"\x30\x03\x02\x01"), None);
        assert_eq!(der::common_name(&c[..c.len() / 2]), None);
    }

    /// The end point is hashed by the signature's hash.
    #[test]
    fn server_end_points() {
        let c = certificate(&rcgen::PKCS_ECDSA_P256_SHA256, "x");
        let want = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &c);
        assert_eq!(der::server_end_point(&c).as_deref(), Some(want.as_ref()));
        let c = certificate(&rcgen::PKCS_ECDSA_P384_SHA384, "x");
        let want = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA384, &c);
        assert_eq!(der::server_end_point(&c).as_deref(), Some(want.as_ref()));
        // Ed25519 names no hash: no channel binding.
        let c = certificate(&rcgen::PKCS_ED25519, "x");
        assert_eq!(der::server_end_point(&c), None);
    }

    /// `parts` within a SEQUENCE.
    fn sequence(parts: &[u8]) -> Vec<u8> {
        let mut s = vec![0x30, 0x82];
        s.extend((parts.len() as u16).to_be_bytes());
        s.extend(parts);
        s
    }

    /// A certificate of version 1: a handshake signed by its key is taken,
    /// one signed by another, or of another message, is not.
    #[test]
    fn an_old_certificate_s_key() {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
        use rustls::SignatureScheme as S;
        let p = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let new = p.self_signed(&key).unwrap().der().to_vec();
        assert_eq!(der::version(&new), Some(3));
        // (SEQUENCE { SEQUENCE { [0] { INTEGER 2 }, …: the five bytes of the
        // version left out.)
        let tbs = new
            .windows(5)
            .position(|w| w == [0xa0, 3, 2, 1, 2])
            .unwrap();
        let old = sequence(&sequence(&new[tbs + 5..]));
        assert_eq!(der::version(&old), Some(1));
        assert_eq!(der::public_key(&old), der::public_key(&new));
        assert!(der::public_key(&old[..60]).is_none());

        let sign = |k: &rcgen::KeyPair, m: &[u8]| {
            let k = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &k.serialize_der());
            let s = k.unwrap().sign(&aws_lc_rs::rand::SystemRandom::new(), m);
            s.unwrap().as_ref().to_vec()
        };
        let known = super::provider().signature_verification_algorithms;
        let good = sign(&key, b"said");
        let check = |m: &[u8], scheme, signature: &[u8], latest| {
            super::by_its_key(&known, m, &old, scheme, signature, latest).is_ok()
        };
        for latest in [false, true] {
            assert!(check(b"said", S::ECDSA_NISTP256_SHA256, &good, latest));
            assert!(!check(b"other", S::ECDSA_NISTP256_SHA256, &good, latest));
            assert!(!check(b"said", S::RSA_PSS_SHA256, &good, latest));
            assert!(!check(b"said", S::ECDSA_NISTP256_SHA256, &[], latest));
            let another = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            let bad = sign(&another, b"said");
            assert!(!check(b"said", S::ECDSA_NISTP256_SHA256, &bad, latest));
        }
        // Only a certificate that could not be read, of an old version.
        let unread = rustls::CertificateError::BadEncoding.into();
        assert!(super::of_an_old_version(&unread, &old));
        assert!(!super::of_an_old_version(&unread, &new));
        let misbehaved = rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme.into();
        assert!(!super::of_an_old_version(&misbehaved, &old));
    }
}
