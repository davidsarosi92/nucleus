// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! nucleus's root key released only to an attested trusted execution
//! environment (PLAN.md §M26 A2): the server runs inside an AMD SEV-SNP or
//! Intel TDX guest or an AWS Nitro enclave, and the service holding the
//! root gives it out only to code whose measurement its policy names — so
//! the operator, the host and the cloud see only ciphertext.
//!
//! Three services, one shape.  A key is made inside the TEE for one
//! release ([`ephemeral::Ephemeral`], RSA-3072); the TEE's evidence
//! ([`tee::Tee`]: Linux's configfs-tsm for SNP and TDX, the Nitro Secure
//! Module) binds that key; the service checks the evidence against its
//! policy and answers with the secret wrapped to the key:
//!
//! - `--root-kms attested-aws-kms:<key>` ([`nitro`]): AWS KMS's `Decrypt`
//!   with a `Recipient` — the key policy's
//!   `kms:RecipientAttestation:ImageSha384` or `:PCR<n>` conditions decide.
//!   Data keys are wrapped by KMS's `Encrypt`, unwrapped this way.
//! - `--root-kms attested-azure-kv:<vault>/<key>/<version>` ([`azure`]):
//!   an SNP report attested by Microsoft Azure Attestation, its token
//!   given to Key Vault's `release` — the key's release policy decides.
//! - `--root-kms attested-kbs:<url>/<repository>/<type>/<tag>` ([`kbs`]):
//!   Trustee's key broker (RCAR), its attestation service's policy
//!   decides.
//!
//! The released key of the last two is the root itself, kept in memory
//! only.  Every root this module gives is of kind `attested:<platform>`,
//! which `nucleus server --confidential` asks for ([`confidential`]).
//!
//! Options after `?` in each URI: `tee=tsm` (configfs-tsm at its place),
//! `tee=tsm:<dir>`, `tee=nsm` (the Nitro Secure Module); by default the
//! one this machine has.

use std::sync::Arc;

use nucleus_server::keyring::{KeyProvider, register_kms};

pub mod azure;
mod cms;
pub mod ephemeral;
pub mod kbs;
pub mod nitro;
pub mod snp;
pub mod tee;

#[cfg(any(test, feature = "mock"))]
pub mod mock;

/// What the kinds of this module's roots begin with.
pub const KIND: &str = "attested:";

/// Lets `--root-kms attested-aws-kms:…`, `attested-azure-kv:…` and
/// `attested-kbs:…` use this module.
pub fn register() {
    register_kms("attested-aws-kms", nitro::open);
    register_kms("attested-azure-kv", azure::open);
    register_kms("attested-kbs", kbs::open);
}

/// Whether `root` may be a confidential server's (`nucleus server
/// --confidential`): released by an attested service to a TEE that is
/// not a test's.  The error says why not.
pub fn confidential(root: &Arc<dyn KeyProvider>) -> Result<(), String> {
    let kind = root.kind();
    match kind.strip_prefix(KIND) {
        Some(p) if p != tee::Platform::Test.name() => Ok(()),
        Some(_) => Err(format!(
            "{} was released to a test's TEE, not an attested one",
            root.describe()
        )),
        None => Err(format!(
            "{} is not released by attestation (kind {kind}): give --root-kms attested-aws-kms:…, attested-azure-kv:… or attested-kbs:…",
            root.describe()
        )),
    }
}

/// `uri`'s part before `?`, and its options (`k=v`, `&`-separated).
pub(crate) fn options(uri: &str) -> (&str, Vec<(String, String)>) {
    let (name, query) = uri.split_once('?').unwrap_or((uri, ""));
    let opts = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_string(), v.to_string())
        })
        .collect();
    (name, opts)
}

/// The option `k` of `opts`.
pub(crate) fn option<'a>(opts: &'a [(String, String)], k: &str) -> Option<&'a str> {
    opts.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

/// Options other than `known`, refused by name.
pub(crate) fn only(opts: &[(String, String)], known: &[&str], what: &str) -> Result<(), String> {
    match opts.iter().find(|(k, _)| !known.contains(&k.as_str())) {
        Some((k, _)) => Err(format!(
            "{what}: unknown option {k} (known: {})",
            known.join(", ")
        )),
        None => Ok(()),
    }
}

/// `b` in base64url without padding.
pub(crate) fn b64url(b: &[u8]) -> String {
    nucleus_sql::ext::base64_encode(b)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// `s` from base64url, padded or not (or from plain base64).
pub(crate) fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut t = s.trim().replace('-', "+").replace('_', "/");
    while !t.len().is_multiple_of(4) {
        t.push('=');
    }
    nucleus_sql::ext::base64_decode(&t)
}

/// `b` in base64 (with padding).
pub(crate) fn b64(b: &[u8]) -> String {
    nucleus_sql::ext::base64_encode(b)
}

/// An HTTP answer: its status, its headers and its body as JSON.
pub(crate) type Answer = (u16, Vec<(String, String)>, serde_json::Value);

/// One HTTP exchange of a JSON API: the status, the headers and the
/// body as JSON (`Null` when not JSON).
pub(crate) fn exchange(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&serde_json::Value>,
    what: &str,
) -> Result<Answer, String> {
    let body = body.map(serde_json::Value::to_string);
    let mut h = headers.to_vec();
    if body.is_some() {
        h.push(("Content-Type", "application/json"));
    }
    let r = nucleus_http::send(&nucleus_http::Request {
        method,
        url,
        headers: &h,
        body: body.as_deref().map(str::as_bytes),
        timeout: std::time::Duration::from_secs(10),
        total: Some(std::time::Duration::from_secs(30)),
        limit: 4 << 20,
        agent: "nucleus-confidential",
    })
    .map_err(|e| format!("{what}: {}", e.message))?;
    let v = serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null);
    Ok((r.status, r.headers, v))
}

/// An error answer's words: the JSON's `detail`, `error.message`,
/// `message` or the status alone.
pub(crate) fn said(status: u16, v: &serde_json::Value) -> String {
    let m = v["detail"]
        .as_str()
        .or_else(|| v["error"]["message"].as_str())
        .or_else(|| v["message"].as_str())
        .or_else(|| v["error"].as_str())
        .unwrap_or("");
    format!("HTTP {status} {m}").trim().to_string()
}
