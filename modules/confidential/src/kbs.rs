// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `--root-kms attested-kbs:<url>/<repository>/<type>/<tag>` (PLAN.md §M26
//! A2d): the root is a resource of a Trustee key broker (Confidential
//! Containers' KBS), released after its attestation service has checked
//! this SEV-SNP or TDX guest's evidence against its policy.
//!
//! The RCAR exchange of Trustee's protocol (version 0.4.0):
//! - `POST /kbs/v0/auth` `{version, tee, extra-params}` → a challenge's
//!   `nonce`, the session in the `kbs-session-id` cookie;
//! - a key is made ([`Ephemeral`]); the report's data is SHA-384 of
//!   `{"tee-pubkey", "nonce", "additional-evidence"}` canonicalized by
//!   RFC 8785 (JCS), zero-padded to 64 bytes;
//! - `POST /kbs/v0/attest` `{runtime-data {nonce, tee-pubkey}, tee-evidence
//!   {primary_evidence, additional_evidence}}` → a token;
//! - `GET /kbs/v0/resource/<repository>/<type>/<tag>` → a flattened JWE:
//!   the content key by `RSA-OAEP-256` to the made key, the resource by
//!   `A256GCM`, the protected header (base64url) its associated data.
//!
//! The evidence: TDX's quote (`{"quote": base64, "cc_eventlog": null}`);
//! SNP's report as the `sev` crate serializes it, with the certificate
//! table's entries (`{"attestation_report", "cert_chain"}`).  The resource
//! is the root: 32 bytes, or 64 hex digits.

use std::sync::Arc;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use nucleus_crypto::keys::LocalRoot;
use nucleus_server::keyring::{Key, KeyProvider};
use serde_json::{Value, json};

use crate::ephemeral::{BITS, Ephemeral, Oaeps};
use crate::tee::{self, Platform, Tee};

/// The protocol's version sent.
pub const VERSION: &str = "0.4.0";
/// The session's cookie.
pub const COOKIE: &str = "kbs-session-id";

/// The resource `uri` names, released at once.
pub fn open(uri: &str) -> Result<Arc<dyn KeyProvider>, String> {
    let (name, opts) = crate::options(uri);
    crate::only(&opts, &["tee"], &format!("attested-kbs:{uri}"))?;
    let broker = Broker::new(name)?;
    let tee = tee::find(crate::option(&opts, "tee"))?;
    Ok(Arc::new(broker.root(&*tee, BITS)?))
}

/// A key broker's resource.
#[derive(Debug)]
pub struct Broker {
    /// `https://kbs.example:8080`.
    base: String,
    /// `<repository>/<type>/<tag>`.
    path: String,
}

/// `v` canonicalized by RFC 8785 (JCS): members sorted by their names'
/// UTF-16 code units, no whitespace, numbers and strings as ECMAScript
/// prints them.
pub fn jcs(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let members: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), jcs(&m[k])))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(jcs).collect::<Vec<_>>().join(",")),
        v => v.to_string(),
    }
}

/// `d` zero-padded (or cut) to `n` bytes, as Trustee's verifiers compare.
fn regular(d: &[u8], n: usize) -> Vec<u8> {
    let mut v = d.to_vec();
    v.resize(n, 0);
    v
}

impl Broker {
    /// The resource `name` names (`<url>/<repository>/<type>/<tag>`).
    pub fn new(name: &str) -> Result<Self, String> {
        let bad =
            || format!("attested-kbs:{name}: name the resource as <url>/<repository>/<type>/<tag>");
        let parts: Vec<&str> = name.rsplitn(4, '/').collect();
        if parts.len() != 4 || parts[..3].iter().any(|p| p.is_empty()) {
            return Err(bad());
        }
        let base = parts[3].trim_end_matches('/');
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(bad());
        }
        Ok(Self {
            base: base.to_string(),
            path: format!("{}/{}/{}", parts[2], parts[1], parts[0]),
        })
    }

    fn describe(&self) -> String {
        format!("the key broker {}'s resource {}", self.base, self.path)
    }

    /// The resource released to `tee`, a key of `bits` made for it.
    pub fn root(&self, tee: &dyn Tee, bits: usize) -> Result<LocalRoot, String> {
        let platform = tee.platform();
        let name = match platform {
            Platform::Snp | Platform::Tdx => platform.name(),
            Platform::Test => "sample",
            Platform::Nitro => {
                return Err(format!(
                    "{}: Trustee does not attest Nitro enclaves",
                    self.describe()
                ));
            }
        };
        let fail = |what: &str, status: u16, v: &Value| {
            format!(
                "{} refused {what}: {}",
                self.describe(),
                crate::said(status, v)
            )
        };
        let (status, headers, challenge) = crate::exchange(
            "POST",
            &format!("{}/kbs/v0/auth", self.base),
            &[],
            Some(&json!({ "version": VERSION, "tee": name, "extra-params": {} })),
            "the key broker's auth",
        )?;
        if status != 200 {
            return Err(fail("the session", status, &challenge));
        }
        let cookie = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| v.split(';').next())
            .find(|c| c.trim_start().starts_with(&format!("{COOKIE}=")))
            .map(|c| c.trim().to_string())
            .ok_or_else(|| format!("{}: no {COOKIE} cookie", self.describe()))?;
        let nonce = challenge["nonce"]
            .as_str()
            .ok_or_else(|| format!("{}: a challenge without a nonce", self.describe()))?;

        let key = Ephemeral::with_bits(bits)?;
        let pubkey = key.jwk("RSA-OAEP-256");
        let bound =
            jcs(&json!({ "tee-pubkey": pubkey, "nonce": nonce, "additional-evidence": "" }));
        let digest = sha384(bound.as_bytes());
        let report = tee.report(&regular(&digest, 64), None)?;
        let evidence = match report.platform {
            Platform::Tdx => json!({ "quote": crate::b64(&report.bytes), "cc_eventlog": null }),
            Platform::Snp => json!({
                "attestation_report": crate::snp::to_json(&report.bytes)?,
                "cert_chain": match &report.aux {
                    Some(t) => crate::snp::certificates_json(t)?,
                    None => Value::Null,
                },
            }),
            // Trustee's sample TEE: its report data as the digest itself.
            Platform::Test => {
                json!({ "svn": "1", "report_data": crate::b64(&digest), "report": crate::b64(&report.bytes) })
            }
            Platform::Nitro => unreachable!("refused above"),
        };
        let session = [("Cookie", cookie.as_str())];
        let (status, _, v) = crate::exchange(
            "POST",
            &format!("{}/kbs/v0/attest", self.base),
            &session,
            Some(&json!({
                "init-data": null,
                "runtime-data": { "nonce": nonce, "tee-pubkey": pubkey },
                "tee-evidence": { "primary_evidence": evidence, "additional_evidence": "" },
            })),
            "the key broker's attest",
        )?;
        if status != 200 {
            return Err(fail("this TEE's evidence", status, &v));
        }
        let token = v["token"].as_str().unwrap_or("");
        let bearer = format!("Bearer {token}");
        let mut h = vec![("Cookie", cookie.as_str())];
        if !token.is_empty() {
            h.push(("Authorization", bearer.as_str()));
        }
        let (status, _, jwe) = crate::exchange(
            "GET",
            &format!("{}/kbs/v0/resource/{}", self.base, self.path),
            &h,
            None,
            "the key broker's resource",
        )?;
        if status != 200 {
            return Err(fail("the resource", status, &jwe));
        }
        let mut secret = open_jwe(&key, &jwe)?;
        let k = root_bytes(&secret);
        secret.fill(0);
        let mut k =
            k.ok_or_else(|| format!("{}: not 32 bytes nor 64 hex digits", self.describe()))?;
        let root = LocalRoot::new(
            Key::new(k),
            &format!("{}{}", crate::KIND, report.platform.name()),
            &format!("{}, released to this TEE by attestation", self.describe()),
        );
        k.fill(0);
        Ok(root)
    }
}

/// SHA-384 of `b`.
fn sha384(b: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha384::digest(b).to_vec()
}

/// A root's 32 bytes: raw, or 64 hex digits (a newline after allowed).
fn root_bytes(s: &[u8]) -> Option<[u8; 32]> {
    if let Ok(k) = <[u8; 32]>::try_from(s) {
        return Some(k);
    }
    let t = std::str::from_utf8(s).ok()?.trim();
    if t.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for (i, c) in t.as_bytes().chunks(2).enumerate() {
        k[i] = u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()?;
    }
    Some(k)
}

/// Flattened JWE `jwe` (`RSA-OAEP-256`, `A256GCM`) opened by `key`.
pub fn open_jwe(key: &Ephemeral, jwe: &Value) -> Result<Vec<u8>, String> {
    let field = |k: &str| {
        jwe[k]
            .as_str()
            .and_then(crate::b64url_decode)
            .ok_or_else(|| format!("the key broker's JWE without {k}"))
    };
    let protected = jwe["protected"]
        .as_str()
        .ok_or("the key broker's JWE without its protected header")?;
    let header: Value = crate::b64url_decode(protected)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("the key broker's JWE: its header is not JSON")?;
    if header["alg"] != "RSA-OAEP-256" || header["enc"] != "A256GCM" {
        return Err(format!(
            "the key broker's JWE is {} / {}, not RSA-OAEP-256 / A256GCM",
            header["alg"], header["enc"]
        ));
    }
    let mut cek = key.open(Oaeps::Sha256, &field("encrypted_key")?)?;
    let iv = field("iv")?;
    let mut body = field("ciphertext")?;
    body.extend(field("tag")?);
    if cek.len() != 32 || iv.len() != 12 {
        cek.fill(0);
        return Err("the key broker's JWE: a content key or IV of the wrong size".into());
    }
    let gcm = aes_gcm::Aes256Gcm::new_from_slice(&cek).map_err(|_| "A256GCM's key".to_string());
    cek.fill(0);
    let nonce: [u8; 12] = iv.as_slice().try_into().unwrap_or_default();
    gcm?.decrypt(
        &nonce.into(),
        Payload {
            msg: &body,
            aad: protected.as_bytes(),
        },
    )
    .map_err(|_| "the key broker's JWE does not open (a byte changed?)".to_string())
}

/// `plain` as a flattened JWE to the key `n`, `e`, as the broker makes it
/// (for the stand-ins).
pub fn seal_jwe(n: &[u8], e: &[u8], plain: &[u8]) -> Result<Value, String> {
    let protected = crate::b64url(br#"{"alg":"RSA-OAEP-256","enc":"A256GCM"}"#);
    let mut cek = [0u8; 32];
    let mut iv = [0u8; 12];
    getrandom::fill(&mut cek).map_err(|e| e.to_string())?;
    getrandom::fill(&mut iv).map_err(|e| e.to_string())?;
    let gcm = aes_gcm::Aes256Gcm::new_from_slice(&cek).map_err(|_| "A256GCM's key".to_string())?;
    let mut ct = gcm
        .encrypt(
            &iv.into(),
            Payload {
                msg: plain,
                aad: protected.as_bytes(),
            },
        )
        .map_err(|_| "A256GCM".to_string())?;
    let tag = ct.split_off(ct.len() - 16);
    let ek = crate::ephemeral::seal(n, e, Oaeps::Sha256, &cek)?;
    cek.fill(0);
    Ok(json!({
        "protected": protected,
        "encrypted_key": crate::b64url(&ek),
        "iv": crate::b64url(&iv),
        "ciphertext": crate::b64url(&ct),
        "tag": crate::b64url(&tag),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JCS: members sorted, nothing between; a JWE sealed to a key opens
    /// with it alone, and not with its header changed; names parsed.
    #[test]
    fn jcs_jwe_and_names() {
        let v = json!({ "nonce": "n", "tee-pubkey": { "n": "x", "e": "AQAB", "kty": "RSA", "alg": "RSA-OAEP-256" }, "additional-evidence": "" });
        assert_eq!(
            jcs(&v),
            r#"{"additional-evidence":"","nonce":"n","tee-pubkey":{"alg":"RSA-OAEP-256","e":"AQAB","kty":"RSA","n":"x"}}"#
        );
        let k = Ephemeral::with_bits(2048).unwrap();
        let (n, e) = k.n_e();
        let jwe = seal_jwe(&n, &e, b"secret").unwrap();
        assert_eq!(open_jwe(&k, &jwe).unwrap(), b"secret");
        let mut other = jwe.clone();
        other["protected"] = json!(crate::b64url(
            br#"{"alg":"RSA-OAEP-256","enc":"A256GCM","x":1}"#
        ));
        assert!(open_jwe(&k, &other).is_err());
        let mut rsa1 = jwe.clone();
        rsa1["protected"] = json!(crate::b64url(br#"{"alg":"RSA1_5","enc":"A256GCM"}"#));
        assert!(open_jwe(&k, &rsa1).unwrap_err().contains("RSA1_5"));

        let b = Broker::new("https://kbs.example:8080/default/nucleus/root").unwrap();
        assert_eq!(b.base, "https://kbs.example:8080");
        assert_eq!(b.path, "default/nucleus/root");
        assert!(Broker::new("kbs.example/a/b/c").is_err());
        assert!(Broker::new("https://kbs.example/a/b").is_err());
        assert_eq!(root_bytes(&[3; 32]), Some([3; 32]));
        assert_eq!(
            root_bytes(format!("{}\n", "ab".repeat(32)).as_bytes()),
            Some([0xab; 32])
        );
        assert_eq!(root_bytes(b"short"), None);
        assert_eq!(regular(&[1; 48], 64)[48..], [0; 16]);
    }
}
