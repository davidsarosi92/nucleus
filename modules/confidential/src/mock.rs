// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Stand-ins, for tests (the `mock` feature; PLAN.md §M26 A2f): a TEE
//! whose reports a stand-in chip signs, and the three services that
//! release a root only to a measurement their policy names — AWS KMS's
//! `Decrypt` for a recipient (by `nucleus-aws-kms`'s stand-in), Azure
//! Attestation with Key Vault's `release`, and a Trustee key broker.
//!
//! Not the platforms' cryptography: a report is "signed" by an HMAC under
//! the stand-in chip's secret, and a service trusts that chip alone —
//! enough to see a report from another chip, or of another measurement,
//! refused; nothing more.  What crosses the wire is the real form (the
//! SNP report's layout and Trustee's JSON of it, the COSE_Sign1 of a
//! Nitro document, CMS, the JWE, Key Vault's wrapping).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use nucleus_crypto::{constant_time_eq, hmac_sha256, keys::to_hex};
use serde_json::{Value, json};

use crate::ephemeral::{jwk_n_e, spki_n_e};
use crate::snp;
use crate::tee::{Platform, Report, Tee};

/// A stand-in TEE: its reports carry `measurement` and are signed under
/// `chip`.
#[derive(Clone, Debug)]
pub struct MockTee {
    /// Which TEE it plays.
    pub platform: Platform,
    /// The measurement of what it runs (SNP's `MEASUREMENT`, TDX's
    /// `MRTD`, Nitro's PCR0).
    pub measurement: [u8; 48],
    /// The chip's secret its reports are signed under.
    pub chip: [u8; 32],
}

/// The stand-in chip's secret the services trust.
pub const CHIP: [u8; 32] = [0xc4; 32];

impl MockTee {
    /// A `platform` TEE running `measurement` on the trusted chip.
    pub fn new(platform: Platform, measurement: [u8; 48]) -> Self {
        Self {
            platform,
            measurement,
            chip: CHIP,
        }
    }
}

/// Where TDX's quote (version 4) has `MRTD` and `REPORTDATA`: after the
/// 48-byte header, in the TD report's body.
const MRTD: usize = 48 + 136;
const TDX_REPORT_DATA: usize = 48 + 520;
const TDX_LEN: usize = 48 + 584;

impl Tee for MockTee {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn report(&self, data: &[u8], public_key: Option<&[u8]>) -> Result<Report, String> {
        let mut d = [0u8; 64];
        d[..data.len()].copy_from_slice(data);
        let sig = hmac_sha256(&self.chip, &[&self.measurement[..], &d].concat());
        let (bytes, aux) = match self.platform {
            Platform::Snp | Platform::Test => {
                let mut r = vec![0u8; snp::LEN];
                r[0] = 3;
                r[0x188] = 0x19;
                r[snp::REPORT_DATA..snp::REPORT_DATA + 64].copy_from_slice(&d);
                r[snp::MEASUREMENT..snp::MEASUREMENT + 48].copy_from_slice(&self.measurement);
                r[snp::SIGNATURE..snp::SIGNATURE + 32].copy_from_slice(&sig);
                let aux = snp::table(&[
                    ("VCEK", b"mock-vcek"),
                    ("ASK", b"mock-ask"),
                    ("ARK", b"mock-ark"),
                ]);
                (r, Some(aux))
            }
            Platform::Tdx => {
                let mut q = vec![0u8; TDX_LEN + 32];
                q[0] = 4;
                q[MRTD..MRTD + 48].copy_from_slice(&self.measurement);
                q[TDX_REPORT_DATA..TDX_REPORT_DATA + 64].copy_from_slice(&d);
                q[TDX_LEN..].copy_from_slice(&sig);
                (q, None)
            }
            Platform::Nitro => (nitro_document(self, data, public_key.unwrap_or(&[])), None),
        };
        Ok(Report {
            platform: self.platform,
            bytes,
            aux,
        })
    }
}

// --- CBOR, the little Nitro's documents need --------------------------

fn cbor_head(major: u8, n: u64, out: &mut Vec<u8>) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend([m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend(n.to_be_bytes());
        }
    }
}

fn cbor_bytes(b: &[u8], out: &mut Vec<u8>) {
    cbor_head(2, b.len() as u64, out);
    out.extend_from_slice(b);
}

fn cbor_text(s: &str, out: &mut Vec<u8>) {
    cbor_head(3, s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

/// A CBOR item read: what the stand-in KMS looks at.
#[derive(Debug, Clone, PartialEq)]
enum Cbor {
    Uint(u64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Null,
}

fn cbor_read(b: &[u8]) -> Result<(Cbor, &[u8]), String> {
    let bad = || "not CBOR".to_string();
    let (&first, mut rest) = b.split_first().ok_or_else(bad)?;
    let (major, info) = (first >> 5, first & 0x1f);
    let n = match info {
        0..=23 => info as u64,
        24..=27 => {
            let len = 1usize << (info - 24);
            let v = rest.get(..len).ok_or_else(bad)?;
            rest = &rest[len..];
            v.iter().fold(0u64, |a, &d| (a << 8) | d as u64)
        }
        _ => return Err("CBOR: an indefinite length".into()),
    };
    let take = |rest: &[u8], n: u64| -> Result<(Vec<u8>, usize), String> {
        let n = n as usize;
        Ok((rest.get(..n).ok_or_else(bad)?.to_vec(), n))
    };
    match major {
        0 => Ok((Cbor::Uint(n), rest)),
        2 => {
            let (v, k) = take(rest, n)?;
            Ok((Cbor::Bytes(v), &rest[k..]))
        }
        3 => {
            let (v, k) = take(rest, n)?;
            Ok((
                Cbor::Text(String::from_utf8(v).map_err(|_| bad())?),
                &rest[k..],
            ))
        }
        4 => {
            let mut items = Vec::new();
            for _ in 0..n {
                let (i, r) = cbor_read(rest)?;
                items.push(i);
                rest = r;
            }
            Ok((Cbor::Array(items), rest))
        }
        5 => {
            let mut items = Vec::new();
            for _ in 0..n {
                let (k, r) = cbor_read(rest)?;
                let (v, r) = cbor_read(r)?;
                items.push((k, v));
                rest = r;
            }
            Ok((Cbor::Map(items), rest))
        }
        6 => cbor_read(rest),
        7 if info == 22 => Ok((Cbor::Null, rest)),
        _ => Err(format!("CBOR: major type {major} not read here")),
    }
}

fn get<'a>(m: &'a Cbor, key: &str) -> Option<&'a Cbor> {
    match m {
        Cbor::Map(items) => items
            .iter()
            .find(|(k, _)| *k == Cbor::Text(key.into()))
            .map(|(_, v)| v),
        _ => None,
    }
}

/// A Nitro attestation document as the NSM makes one: COSE_Sign1 (tag
/// 18) of the CBOR map, ES384's protected header; the stand-in's
/// signature an HMAC of the payload.
fn nitro_document(tee: &MockTee, user_data: &[u8], public_key: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    cbor_head(5, 9, &mut p);
    cbor_text("module_id", &mut p);
    cbor_text("i-mock-enc0123456789", &mut p);
    cbor_text("digest", &mut p);
    cbor_text("SHA384", &mut p);
    cbor_text("timestamp", &mut p);
    cbor_head(0, 1_766_000_000_000, &mut p);
    cbor_text("pcrs", &mut p);
    cbor_head(5, 3, &mut p);
    for (i, v) in [(0u64, tee.measurement), (1, [1; 48]), (2, [2; 48])] {
        cbor_head(0, i, &mut p);
        cbor_bytes(&v, &mut p);
    }
    cbor_text("certificate", &mut p);
    cbor_bytes(b"mock-certificate", &mut p);
    cbor_text("cabundle", &mut p);
    cbor_head(4, 1, &mut p);
    cbor_bytes(b"mock-root", &mut p);
    cbor_text("public_key", &mut p);
    cbor_bytes(public_key, &mut p);
    cbor_text("user_data", &mut p);
    cbor_bytes(user_data, &mut p);
    cbor_text("nonce", &mut p);
    p.push(0xf6);
    let mut doc = vec![0xd2];
    cbor_head(4, 4, &mut doc);
    cbor_bytes(&[0xa1, 0x01, 0x38, 0x22], &mut doc);
    cbor_head(5, 0, &mut doc);
    cbor_bytes(&p, &mut doc);
    cbor_bytes(&hmac_sha256(&tee.chip, &p), &mut doc);
    doc
}

/// What a service's policy wants: a report of the trusted chip, of this
/// measurement.
#[derive(Clone, Debug)]
pub struct Policy {
    /// The measurement allowed (`ImageSha384` / PCR0, SNP's launch
    /// measurement, TDX's MRTD).
    pub measurement: [u8; 48],
}

/// Whether `sig` is the trusted chip's over `measurement` and `data`.
fn chip_signed(measurement: &[u8], data: &[u8], sig: &[u8]) -> Result<(), String> {
    let want = hmac_sha256(&CHIP, &[measurement, data].concat());
    if !constant_time_eq(&want, sig) {
        return Err("the report's signature is not the trusted chip's".into());
    }
    Ok(())
}

/// The report data of raw SNP report `r`, if the trusted chip signed it.
fn snp_signed(r: &[u8]) -> Result<Vec<u8>, String> {
    if r.len() != snp::LEN {
        return Err("not an SNP report".into());
    }
    let m = &r[snp::MEASUREMENT..snp::MEASUREMENT + 48];
    let d = &r[snp::REPORT_DATA..snp::REPORT_DATA + 64];
    chip_signed(m, d, &r[snp::SIGNATURE..snp::SIGNATURE + 32])?;
    Ok(d.to_vec())
}

impl Policy {
    fn signed(&self, measurement: &[u8], data: &[u8], sig: &[u8]) -> Result<(), String> {
        chip_signed(measurement, data, sig)?;
        if !constant_time_eq(measurement, &self.measurement) {
            return Err(format!(
                "the measurement {} is not the one allowed",
                to_hex(measurement)
            ));
        }
        Ok(())
    }

    /// A Nitro document's `public_key`, if the chip signed it and its
    /// PCR0 is allowed.
    fn nitro(&self, doc: &[u8]) -> Result<Vec<u8>, String> {
        let (cose, _) = cbor_read(doc)?;
        let Cbor::Array(parts) = cose else {
            return Err("not COSE_Sign1".into());
        };
        let (Some(Cbor::Bytes(payload)), Some(Cbor::Bytes(sig))) = (parts.get(2), parts.get(3))
        else {
            return Err("not COSE_Sign1".into());
        };
        if !constant_time_eq(&hmac_sha256(&CHIP, payload), sig) {
            return Err("the document's signature is not the trusted NSM's".into());
        }
        let (m, _) = cbor_read(payload)?;
        let pcr0 = match get(&m, "pcrs") {
            Some(Cbor::Map(p)) => p
                .iter()
                .find(|(k, _)| *k == Cbor::Uint(0))
                .and_then(|(_, v)| match v {
                    Cbor::Bytes(b) => Some(b.clone()),
                    _ => None,
                }),
            _ => None,
        }
        .ok_or("a document without PCR0")?;
        if !constant_time_eq(&pcr0, &self.measurement) {
            return Err(format!("PCR0 {} is not the one allowed", to_hex(&pcr0)));
        }
        match get(&m, "public_key") {
            Some(Cbor::Bytes(k)) if !k.is_empty() => Ok(k.clone()),
            _ => Err("a document without a public key".into()),
        }
    }

    /// The report data of SNP report `j` in the `sev` crate's form.
    fn snp_json(&self, j: &Value) -> Result<Vec<u8>, String> {
        let field = |k: &str| snp::array(&j[k]).ok_or(format!("an SNP report without {k}"));
        let m = field("measurement")?;
        let d = field("report_data")?;
        let r = snp::array(&j["signature"]["r"]).ok_or("an SNP report without its signature")?;
        self.signed(&m, &d, &r[..32])?;
        Ok(d)
    }

    /// The report data of TDX quote `q`, if allowed.
    fn tdx(&self, q: &[u8]) -> Result<Vec<u8>, String> {
        if q.len() != TDX_LEN + 32 {
            return Err("not a TDX quote".into());
        }
        let m = &q[MRTD..MRTD + 48];
        let d = &q[TDX_REPORT_DATA..TDX_REPORT_DATA + 64];
        self.signed(m, d, &q[TDX_LEN..])?;
        Ok(d.to_vec())
    }

    /// What KMS's stand-in answers a recipient with: the plaintext as
    /// CMS to the document's key, or KMS's refusal of a document the key
    /// policy's conditions do not allow.
    pub fn kms_recipient(&self) -> nucleus_aws_kms::mock::Recipient {
        let p = self.clone();
        Arc::new(move |recipient: &Value, plain: &[u8]| {
            let deny = |m: String| ("AccessDeniedException".to_string(), m);
            if recipient["KeyEncryptionAlgorithm"] != crate::nitro::KEY_ENCRYPTION {
                return Err((
                    "ValidationException".into(),
                    "KeyEncryptionAlgorithm".into(),
                ));
            }
            let doc = recipient["AttestationDocument"]
                .as_str()
                .and_then(nucleus_sql::ext::base64_decode)
                .ok_or_else(|| {
                    (
                        "ValidationException".to_string(),
                        "AttestationDocument".to_string(),
                    )
                })?;
            let key = p.nitro(&doc).map_err(|e| {
                deny(format!(
                    "not allowed by the key policy's kms:RecipientAttestation conditions: {e}"
                ))
            })?;
            let (n, e) = spki_n_e(&key).map_err(deny)?;
            crate::cms::seal(&n, &e, plain).map_err(deny)
        })
    }
}

// --- HTTP, for the services ---------------------------------------------

/// A request the stand-ins answer.
pub struct Req {
    /// The method.
    pub method: String,
    /// The path, without the query.
    pub path: String,
    /// The headers, names lowercased.
    pub headers: Vec<(String, String)>,
    /// The body as JSON (`Null` when not).
    pub body: Value,
}

impl Req {
    fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    }
}

type Handler = Arc<dyn Fn(&Req) -> (u16, Vec<(String, String)>, Value) + Send + Sync>;

/// Serves `h` on a loopback port: its `http://127.0.0.1:<port>`.
fn serve(h: Handler) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let addr = format!("http://{}", listener.local_addr().expect("bound"));
    std::thread::spawn(move || {
        for c in listener.incoming().flatten() {
            let h = Arc::clone(&h);
            std::thread::spawn(move || one(c, &h));
        }
    });
    addr
}

fn one(mut c: TcpStream, h: &Handler) {
    let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    let head_end = loop {
        let Ok(n) = c.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = raw[head_end + 4..].to_vec();
    while body.len() < len {
        let Ok(n) = c.read(&mut buf) else { return };
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("").to_string();
    let req = Req {
        method,
        path,
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    let (status, extra, v) = h(&req);
    let body = v.to_string();
    let mut out = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&body);
    let _ = c.write_all(out.as_bytes());
}

fn problem(status: u16, detail: &str) -> (u16, Vec<(String, String)>, Value) {
    (
        status,
        vec![],
        json!({ "detail": detail, "error": { "code": "Forbidden", "message": detail } }),
    )
}

// --- Azure Attestation and Key Vault --------------------------------------

/// Stand-ins for Entra ID's token endpoint, Azure Attestation and a Key
/// Vault holding one releasable key, on one loopback port.
pub struct Azure {
    /// `http://127.0.0.1:<port>`: the vault, MAA and the authority at once.
    pub addr: String,
    /// The key's 32 bytes, for a test to compare.
    pub key: [u8; 32],
    releases: Arc<Mutex<usize>>,
}

const MAA_SECRET: &[u8] = b"mock-maa-signing-key";
const TOKEN: &str = "mock-access-token";

fn sign_jws(payload: &Value) -> String {
    let h = crate::b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let p = crate::b64url(payload.to_string().as_bytes());
    let s = crate::b64url(&hmac_sha256(MAA_SECRET, format!("{h}.{p}").as_bytes()));
    format!("{h}.{p}.{s}")
}

fn read_jws(t: &str) -> Option<Value> {
    let parts: Vec<&str> = t.split('.').collect();
    let [h, p, s] = parts[..] else { return None };
    let want = hmac_sha256(MAA_SECRET, format!("{h}.{p}").as_bytes());
    if !constant_time_eq(&crate::b64url_decode(s)?, &want) {
        return None;
    }
    serde_json::from_slice(&crate::b64url_decode(p)?).ok()
}

impl Azure {
    /// The stand-ins, the key `name` (version `version`) released under a
    /// policy wanting `policy`'s launch measurement, wrapped by `enc`.
    pub fn start(name: &str, version: &str, policy: Policy, enc: &'static str) -> Self {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("random");
        let releases = Arc::new(Mutex::new(0));
        let count = Arc::clone(&releases);
        let release_path = format!("/keys/{name}/{version}/release");
        let version = version.to_string();
        let want = to_hex(&policy.measurement);
        let handler: Handler = Arc::new(move |r: &Req| {
            if r.path.ends_with("/oauth2/v2.0/token") && r.method == "POST" {
                return (
                    200,
                    vec![],
                    json!({ "access_token": TOKEN, "expires_in": 3600, "token_type": "Bearer" }),
                );
            }
            if r.path == "/attest/SevSnpVm" && r.method == "POST" {
                let evidence: Option<Value> = r.body["report"]
                    .as_str()
                    .and_then(crate::b64url_decode)
                    .and_then(|b| serde_json::from_slice(&b).ok());
                let Some(report) = evidence
                    .as_ref()
                    .and_then(|e| e["SnpReport"].as_str())
                    .and_then(crate::b64url_decode)
                else {
                    return problem(400, "no SnpReport");
                };
                if evidence
                    .as_ref()
                    .and_then(|e| e["VcekCertChain"].as_str())
                    .is_none()
                {
                    return problem(400, "no VcekCertChain");
                }
                let runtime = r.body["runtimeData"]["data"]
                    .as_str()
                    .and_then(crate::b64url_decode)
                    .unwrap_or_default();
                // MAA vouches for any genuine report; the release policy
                // decides on its claims.
                let data = match snp_signed(&report) {
                    Ok(d) => d,
                    Err(e) => return problem(400, &e),
                };
                if data[..32] != nucleus_crypto::sha256(&runtime) || data[32..] != [0; 32] {
                    return problem(400, "the runtime data is not the report's");
                }
                let claims = json!({
                    "x-ms-attestation-type": "sevsnpvm",
                    "x-ms-sevsnpvm-launchmeasurement": to_hex(&report[snp::MEASUREMENT..snp::MEASUREMENT + 48]),
                    "x-ms-runtime": serde_json::from_slice::<Value>(&runtime).unwrap_or(Value::Null),
                });
                return (200, vec![], json!({ "token": sign_jws(&claims) }));
            }
            if r.path == release_path && r.method == "POST" {
                if r.header("authorization") != Some(&format!("Bearer {TOKEN}")) {
                    return problem(401, "Unauthorized");
                }
                let Some(claims) = r.body["target"].as_str().and_then(read_jws) else {
                    return problem(400, "the target is not an attestation token");
                };
                if claims["x-ms-sevsnpvm-launchmeasurement"] != want.as_str() {
                    return problem(
                        403,
                        "Target environment attestation statement cannot be verified.",
                    );
                }
                let jwk = &claims["x-ms-runtime"]["keys"][0];
                let Ok((n, e)) = jwk_n_e(jwk) else {
                    return problem(400, "no key in x-ms-runtime");
                };
                let Ok(ct) = crate::azure::wrap_for(&n, &e, enc, &key) else {
                    return problem(500, "wrap");
                };
                *count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                let hsm = json!({
                    "schema_version": "1.0",
                    "header": { "kid": jwk["kid"], "alg": "dir", "enc": enc },
                    "ciphertext": crate::b64url(&ct),
                });
                let result = json!({ "response": { "key": { "key": {
                    "kid": format!("https://vault/keys/{version}"),
                    "kty": "oct-HSM",
                    "key_ops": ["encrypt", "decrypt"],
                    "key_hsm": crate::b64url(hsm.to_string().as_bytes()),
                }}}});
                return (200, vec![], json!({ "value": sign_jws(&result) }));
            }
            problem(404, "not found")
        });
        let addr = serve(handler);
        Self {
            addr,
            key,
            releases,
        }
    }
}

impl Azure {
    /// The environment of a client of these stand-ins (a service
    /// principal's secret; the authority here).
    pub fn env(&self) -> impl Fn(&str) -> Option<String> + use<> {
        let vars: BTreeMap<&str, String> = [
            ("AZURE_TENANT_ID", "mock-tenant".to_string()),
            ("AZURE_CLIENT_ID", "mock-client".to_string()),
            ("AZURE_CLIENT_SECRET", "mock-secret".to_string()),
            ("AZURE_AUTHORITY_HOST", self.addr.clone()),
        ]
        .into_iter()
        .collect();
        move |k| vars.get(k).cloned()
    }

    /// Keys released.
    pub fn releases(&self) -> usize {
        *self.releases.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// --- A Trustee key broker --------------------------------------------------

/// A stand-in key broker with one resource, released to evidence its
/// policy allows; its attestation service's checks done in it.
pub struct Kbs {
    /// `http://127.0.0.1:<port>`.
    pub addr: String,
    /// The resource's path (`<repository>/<type>/<tag>`).
    pub path: String,
}

#[derive(Default)]
struct Session {
    nonce: String,
    tee: String,
    /// The attested key, once its evidence passed.
    key: Option<Value>,
}

impl Kbs {
    /// The stand-in, `resource` at `default/nucleus/root`, released under
    /// `policy`.
    pub fn start(policy: Policy, resource: Vec<u8>) -> Self {
        let path = "default/nucleus/root".to_string();
        let sessions: Arc<Mutex<BTreeMap<String, Session>>> = Arc::default();
        let at = format!("/kbs/v0/resource/{path}");
        let handler: Handler = Arc::new(move |r: &Req| {
            let mut s = sessions.lock().unwrap_or_else(|e| e.into_inner());
            let id = r
                .header("cookie")
                .and_then(|c| {
                    c.split(';')
                        .find_map(|p| p.trim().strip_prefix("kbs-session-id="))
                })
                .unwrap_or("")
                .to_string();
            match (r.method.as_str(), r.path.as_str()) {
                ("POST", "/kbs/v0/auth") => {
                    if r.body["version"] != crate::kbs::VERSION {
                        return problem(401, "protocol version");
                    }
                    let mut n = [0u8; 32];
                    let _ = getrandom::fill(&mut n);
                    let id = to_hex(&n[..16]);
                    let nonce = crate::b64(&n);
                    s.insert(
                        id.clone(),
                        Session {
                            nonce: nonce.clone(),
                            tee: r.body["tee"].as_str().unwrap_or("").to_string(),
                            key: None,
                        },
                    );
                    (
                        200,
                        vec![(
                            "set-cookie".into(),
                            format!("kbs-session-id={id}; Path=/; HttpOnly"),
                        )],
                        json!({ "nonce": nonce, "extra-params": "" }),
                    )
                }
                ("POST", "/kbs/v0/attest") => {
                    let Some(session) = s.get_mut(&id) else {
                        return problem(401, "no session");
                    };
                    let rd = &r.body["runtime-data"];
                    if rd["nonce"] != session.nonce.as_str() {
                        return problem(401, "the nonce is not the challenge's");
                    }
                    let bound = crate::kbs::jcs(&json!({
                        "tee-pubkey": rd["tee-pubkey"],
                        "nonce": rd["nonce"],
                        "additional-evidence": r.body["tee-evidence"]["additional_evidence"],
                    }));
                    use sha2::Digest;
                    let mut want = sha2::Sha384::digest(bound.as_bytes()).to_vec();
                    want.resize(64, 0);
                    let ev = &r.body["tee-evidence"]["primary_evidence"];
                    let data = match session.tee.as_str() {
                        "snp" => policy.snp_json(&ev["attestation_report"]),
                        "tdx" => ev["quote"]
                            .as_str()
                            .and_then(nucleus_sql::ext::base64_decode)
                            .ok_or("no quote".to_string())
                            .and_then(|q| policy.tdx(&q)),
                        t => Err(format!("the policy allows no {t} TEE")),
                    };
                    match data {
                        Ok(d) if d == want => {
                            session.key = Some(rd["tee-pubkey"].clone());
                            (200, vec![], json!({ "token": "mock-attestation-token" }))
                        }
                        Ok(_) => problem(401, "the report data does not bind the runtime data"),
                        Err(e) => problem(401, &format!("attestation failed: {e}")),
                    }
                }
                ("GET", p) if p == at => {
                    let Some(key) = s.get(&id).and_then(|x| x.key.clone()) else {
                        return problem(401, "not attested");
                    };
                    match jwk_n_e(&key).and_then(|(n, e)| crate::kbs::seal_jwe(&n, &e, &resource)) {
                        Ok(jwe) => (200, vec![], jwe),
                        Err(e) => problem(500, &e),
                    }
                }
                _ => problem(404, "not found"),
            }
        });
        Self {
            addr: serve(handler),
            path,
        }
    }

    /// The resource's URI after `attested-kbs:`.
    pub fn uri(&self) -> String {
        format!("{}/{}", self.addr, self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::Release;
    use crate::kbs::Broker;
    use crate::nitro::AttestedAwsKms;
    use nucleus_aws_kms::AwsKms;
    use nucleus_server::keyring::{Key, KeyProvider};

    const GOOD: [u8; 48] = [0x11; 48];
    const OTHER: [u8; 48] = [0x22; 48];

    /// The error of a release that should have been refused.
    fn err<T>(r: Result<T, String>) -> String {
        match r {
            Err(e) => e,
            Ok(_) => panic!("released"),
        }
    }

    fn policy() -> Policy {
        Policy { measurement: GOOD }
    }

    /// PLAN.md §M26's "done when", on AWS: a data key wrapped by KMS opens
    /// in the enclave KMS's policy names, and is refused to an enclave of
    /// another measurement and to a document another chip signed.
    #[test]
    fn kms_releases_to_the_measured_enclave_only() {
        let m = nucleus_aws_kms::mock::Mock::start();
        m.set_recipient(policy().kms_recipient());
        let arn = m.add_key("alias/enclave");
        let p = |tee: MockTee| {
            AttestedAwsKms::new(
                AwsKms::new("alias/enclave", m.env()).unwrap(),
                Arc::new(tee),
            )
            .with_bits(2048)
        };
        let good = p(MockTee::new(Platform::Nitro, GOOD));
        assert_eq!(good.id(), format!("attested-aws-kms:{arn}"));
        assert_eq!(good.kind(), "attested:nitro");
        let dek = Key::new([0x42; 32]);
        let blob = good.wrap("data", &dek).unwrap();
        assert_eq!(good.unwrap("data", &blob).unwrap().bytes(), dek.bytes());
        assert!(good.unwrap("backup", &blob).is_err());

        let e = p(MockTee::new(Platform::Nitro, OTHER))
            .unwrap("data", &blob)
            .unwrap_err();
        assert!(
            e.contains("AccessDeniedException") && e.contains("PCR0"),
            "{e}"
        );
        let mut forged = MockTee::new(Platform::Nitro, GOOD);
        forged.chip = [0; 32];
        let e = p(forged).unwrap("data", &blob).unwrap_err();
        assert!(e.contains("not the trusted NSM"), "{e}");
    }

    /// On Azure: the key released to the SNP guest the release policy
    /// names — the same key each time —, refused to another measurement.
    #[test]
    fn key_vault_releases_to_the_measured_guest_only() {
        for enc in ["RSA_AES_KEY_WRAP_256", "CKM_RSA_AES_KEY_WRAP"] {
            let az = Azure::start("root", "v1", policy(), enc);
            let name = format!("{}/keys/root/v1", az.addr);
            let release = Release::new(&name, &az.addr, az.env()).unwrap();
            let tee = MockTee::new(Platform::Snp, GOOD);
            let root = release.root(&tee, None, 2048).unwrap();
            assert_eq!(root.kind(), "attested:snp");
            assert_eq!(
                root.id(),
                Key::new(az.key).id(nucleus_crypto::keys::ROOT_ID_LABEL)
            );
            let again = release.root(&tee, None, 2048).unwrap();
            assert_eq!(again.id(), root.id());
            assert_eq!(az.releases(), 2);

            let e = err(release.root(&MockTee::new(Platform::Snp, OTHER), None, 2048));
            assert!(e.contains("cannot be verified"), "{e}");
            assert_eq!(az.releases(), 2);
            let e = err(release.root(&MockTee::new(Platform::Tdx, GOOD), None, 2048));
            assert!(e.contains("SEV-SNP"), "{e}");
        }
        assert!(Release::new("vault/key", "http://x", |_: &str| None).is_err());
    }

    /// With Trustee: the resource released to the SNP or TDX guest the
    /// policy names, refused to another measurement or another chip.
    #[test]
    fn the_key_broker_releases_to_the_measured_guest_only() {
        let kbs = Kbs::start(policy(), vec![0x33; 32]);
        let broker = Broker::new(&kbs.uri()).unwrap();
        for platform in [Platform::Snp, Platform::Tdx] {
            let root = broker.root(&MockTee::new(platform, GOOD), 2048).unwrap();
            assert_eq!(root.kind(), format!("attested:{}", platform.name()));
            assert_eq!(
                root.id(),
                Key::new([0x33; 32]).id(nucleus_crypto::keys::ROOT_ID_LABEL)
            );
            let e = err(broker.root(&MockTee::new(platform, OTHER), 2048));
            assert!(e.contains("not the one allowed"), "{e}");
            let mut forged = MockTee::new(platform, GOOD);
            forged.chip = [1; 32];
            let e = err(broker.root(&forged, 2048));
            assert!(e.contains("not the trusted chip"), "{e}");
        }
        let hex = Kbs::start(policy(), format!("{}\n", "5a".repeat(32)).into_bytes());
        let root = Broker::new(&hex.uri())
            .unwrap()
            .root(&MockTee::new(Platform::Snp, GOOD), 2048)
            .unwrap();
        assert_eq!(
            root.id(),
            Key::new([0x5a; 32]).id(nucleus_crypto::keys::ROOT_ID_LABEL)
        );
        let e = err(broker.root(&MockTee::new(Platform::Nitro, GOOD), 2048));
        assert!(e.contains("Nitro"), "{e}");
    }

    /// `--confidential`'s check: attested roots pass, a test TEE's and a
    /// local one do not.
    #[test]
    fn only_attested_roots_are_confidential() {
        let kbs = Kbs::start(policy(), vec![0x33; 32]);
        let broker = Broker::new(&kbs.uri()).unwrap();
        let root: Arc<dyn KeyProvider> = Arc::new(
            broker
                .root(&MockTee::new(Platform::Snp, GOOD), 2048)
                .unwrap(),
        );
        assert!(crate::confidential(&root).is_ok());
        let local: Arc<dyn KeyProvider> = Arc::new(nucleus_crypto::keys::LocalRoot::new(
            Key::new([1; 32]),
            "database",
            "a file",
        ));
        let e = crate::confidential(&local).unwrap_err();
        assert!(e.contains("not released by attestation"), "{e}");
        let test: Arc<dyn KeyProvider> = Arc::new(nucleus_crypto::keys::LocalRoot::new(
            Key::new([1; 32]),
            "attested:test",
            "a test's",
        ));
        assert!(crate::confidential(&test).unwrap_err().contains("test"));
    }
}
