// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `--root-kms attested-azure-kv:<vault>/<key>/<version>?maa=<endpoint>`
//! (PLAN.md §M26 A2c): the root is a Key Vault key (exportable, of type
//! `oct-HSM`, 256 bits) released only to an SEV-SNP guest whose report
//! Microsoft Azure Attestation vouches for and whose claims the key's
//! release policy wants.
//!
//! At open: a key is made ([`Ephemeral`]); the runtime data is a JWKS of
//! it (`{"keys": [{"kid", "kty": "RSA", "key_ops": ["encrypt"], "n",
//! "e"}]}`); the SNP report is asked for with SHA-256 of the runtime data
//! as its report data (zero-padded to 64 bytes); MAA's `attest/SevSnpVm`
//! takes the report and the VCEK's chain (`{"SnpReport", "VcekCertChain"}`)
//! with the runtime data, and answers a token whose `x-ms-runtime.keys`
//! holds the key; Key Vault's `release`, given the token as `target`,
//! answers the key wrapped to it (`RSA_AES_KEY_WRAP_256`: RSA-OAEP with
//! SHA-256 of a transient AES key, then AES Key Wrap with Padding, RFC
//! 5649, of the key).  The released key is the root, kept in memory.
//!
//! The VCEK's chain comes from the report's certificate table
//! (configfs-tsm's `auxblob`), or from a PEM file (`chain=<file>`).  Key
//! Vault's credentials are `nucleus-azure-kv`'s.  On Azure's confidential
//! VMs the guest sits under a paravisor and gets its report through the
//! vTPM instead: that path is PLAN.md §M26 A2g's, later.

use std::sync::Arc;

use aes::cipher::KeyInit;
use nucleus_azure_kv::AzureKeyVault;
use nucleus_crypto::keys::LocalRoot;
use nucleus_server::keyring::{Key, KeyProvider};
use serde_json::{Value, json};

use crate::ephemeral::{BITS, Ephemeral, Oaeps};
use crate::tee::{self, Platform, Tee};

/// MAA's API version asked for.
pub const MAA_API_VERSION: &str = "2025-06-01";
/// How the released key is wrapped.
pub const ENC: &str = "RSA_AES_KEY_WRAP_256";
/// The key's `kid` in the runtime data.
pub const KID: &str = "nucleus-tee";

/// The key `uri` names, released at once.
pub fn open(uri: &str) -> Result<Arc<dyn KeyProvider>, String> {
    let (name, opts) = crate::options(uri);
    let what = format!("attested-azure-kv:{uri}");
    crate::only(&opts, &["maa", "tee", "chain"], &what)?;
    let maa = crate::option(&opts, "maa")
        .ok_or_else(|| format!("{what}: no ?maa=<Azure Attestation's endpoint>"))?;
    let chain = match crate::option(&opts, "chain") {
        Some(f) => Some(std::fs::read_to_string(f).map_err(|e| format!("chain={f}: {e}"))?),
        None => None,
    };
    let release = Release::new(name, maa, |k| std::env::var(k).ok())?;
    let tee = tee::find(crate::option(&opts, "tee"))?;
    Ok(Arc::new(release.root(&*tee, chain.as_deref(), BITS)?))
}

/// A Key Vault key to be released, and the attestation service that
/// vouches for the TEE.
pub struct Release {
    vault: AzureKeyVault,
    version: String,
    maa: String,
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

impl Release {
    /// `name` (`<vault>/<key>/<version>`, or the key's URL with its
    /// version), vouched for by `maa`, Key Vault's credentials found by
    /// `env`.
    pub fn new(
        name: &str,
        maa: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let bad = || format!("attested-azure-kv:{name}: name the key as <vault>/<key>/<version>");
        let (key, version) = name.rsplit_once('/').ok_or_else(bad)?;
        if version.is_empty() || !version.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(bad());
        }
        Ok(Self {
            vault: AzureKeyVault::unchecked(key, env)?,
            version: version.to_string(),
            maa: maa.trim_end_matches('/').to_string(),
        })
    }

    fn describe(&self) -> String {
        format!(
            "the Key Vault key {}/keys/{}/{}",
            self.vault.vault(),
            self.vault.key(),
            self.version
        )
    }

    /// The key released to `tee` (the VCEK's chain from its report's
    /// table, else `chain`), a key of `bits` made for it.
    pub fn root(
        &self,
        tee: &dyn Tee,
        chain: Option<&str>,
        bits: usize,
    ) -> Result<LocalRoot, String> {
        let key = Ephemeral::with_bits(bits)?;
        let (n, e) = key.n_e();
        let runtime = json!({ "keys": [{
            "kid": KID, "kty": "RSA", "key_ops": ["encrypt"],
            "n": crate::b64url(&n), "e": crate::b64url(&e),
        }]})
        .to_string();
        let mut data = [0u8; 64];
        data[..32].copy_from_slice(&nucleus_crypto::sha256(runtime.as_bytes()));
        let report = tee.report(&data, None)?;
        if report.platform != Platform::Snp && report.platform != Platform::Test {
            return Err(format!(
                "{}: Azure Attestation's SevSnpVm takes SEV-SNP reports, not {}'s",
                self.describe(),
                report.platform.name()
            ));
        }
        let chain = match (chain, &report.aux) {
            (Some(c), _) => c.to_string(),
            (None, Some(t)) => crate::snp::chain_pem(t)?,
            (None, None) => {
                return Err(format!(
                    "{}: no VCEK chain beside the report: give ?chain=<PEM file>",
                    self.describe()
                ));
            }
        };
        let evidence = json!({
            "SnpReport": crate::b64url(&report.bytes),
            "VcekCertChain": crate::b64url(chain.as_bytes()),
        })
        .to_string();
        let (status, _, v) = crate::exchange(
            "POST",
            &format!("{}/attest/SevSnpVm?api-version={MAA_API_VERSION}", self.maa),
            &[],
            Some(&json!({
                "report": crate::b64url(evidence.as_bytes()),
                "runtimeData": { "data": crate::b64url(runtime.as_bytes()), "dataType": "JSON" },
            })),
            "Azure Attestation",
        )?;
        if status != 200 {
            return Err(format!(
                "Azure Attestation refused this TEE's report: {}",
                crate::said(status, &v)
            ));
        }
        let token = v["token"]
            .as_str()
            .ok_or("Azure Attestation answered without a token")?;
        let r = self.vault.call(
            "POST",
            &format!("/{}/release", self.version),
            Some(&json!({ "target": token, "enc": ENC })),
        )?;
        let wrapped = released(&r)?;
        let mut bytes = unwrap(&key, &wrapped)?;
        let k: Result<[u8; 32], _> = bytes.as_slice().try_into();
        bytes.fill(0);
        let mut k = k.map_err(|_| {
            format!(
                "{}: released {} bytes, not a 256-bit key",
                self.describe(),
                bytes.len()
            )
        })?;
        let root = LocalRoot::new(
            Key::new(k),
            &format!("{}{}", crate::KIND, report.platform.name()),
            &format!("{}, released to this TEE by attestation", self.describe()),
        );
        k.fill(0);
        Ok(root)
    }
}

/// The wrapped key of `release`'s answer: `value` is a JWS (its payload
/// the result) or the result itself; the key's `key_hsm` is base64url of
/// `{"header": {"enc"}, "ciphertext"}`.  The `enc` and the ciphertext.
fn released(r: &Value) -> Result<(String, Vec<u8>), String> {
    let value = r["value"]
        .as_str()
        .ok_or("Key Vault's release answered without a value")?;
    let parts: Vec<&str> = value.split('.').collect();
    let body = if parts.len() == 3 { parts[1] } else { value };
    let result: Value = crate::b64url_decode(body)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("Key Vault's release: its value is not a signed result")?;
    let key = [
        &result["response"]["key"]["key"],
        &result["key"]["key"],
        &result["key"],
    ]
    .into_iter()
    .find(|k| k["key_hsm"].is_string())
    .ok_or("Key Vault's release: no key_hsm in the result")?;
    let hsm: Value = key["key_hsm"]
        .as_str()
        .and_then(crate::b64url_decode)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("Key Vault's release: key_hsm is not JSON")?;
    let enc = hsm["header"]["enc"].as_str().unwrap_or(ENC).to_string();
    let ct = hsm["ciphertext"]
        .as_str()
        .and_then(crate::b64url_decode)
        .ok_or("Key Vault's release: key_hsm without a ciphertext")?;
    Ok((enc, ct))
}

/// The OAEP hash of Key Vault's wrapping `enc`.
fn hash_of(enc: &str) -> Result<Oaeps, String> {
    match enc {
        "CKM_RSA_AES_KEY_WRAP" => Ok(Oaeps::Sha1),
        "RSA_AES_KEY_WRAP_256" => Ok(Oaeps::Sha256),
        "RSA_AES_KEY_WRAP_384" => Ok(Oaeps::Sha384),
        e => Err(format!("Key Vault wrapped the key by {e}, not known")),
    }
}

/// `(enc, ciphertext)` opened by `key`: the transient AES key by RSA-OAEP
/// (the first modulus-length bytes), then the key by AES-KWP.
fn unwrap(key: &Ephemeral, (enc, ct): &(String, Vec<u8>)) -> Result<Vec<u8>, String> {
    let n = key.size();
    if ct.len() <= n {
        return Err("Key Vault's release: a wrapped key too short".into());
    }
    let mut kek = key.open(hash_of(enc)?, &ct[..n])?;
    let wrapped = &ct[n..];
    let mut buf = vec![0u8; wrapped.len()];
    let r = match kek.len() {
        16 => kwp::<aes::Aes128, 16>(&kek, wrapped, &mut buf),
        24 => kwp::<aes::Aes192, 24>(&kek, wrapped, &mut buf),
        32 => kwp::<aes::Aes256, 32>(&kek, wrapped, &mut buf),
        l => Err(format!("Key Vault's release: a transient key of {l} bytes")),
    };
    kek.fill(0);
    buf.fill(0);
    r
}

/// `wrapped` unwrapped by AES-KWP under `kek` (`N` bytes of AES `C`).
fn kwp<C, const N: usize>(kek: &[u8], wrapped: &[u8], buf: &mut [u8]) -> Result<Vec<u8>, String>
where
    aes_kw::AesKwp<C>: KeyInit,
    for<'a> &'a aes::cipher::Key<aes_kw::AesKwp<C>>: From<&'a [u8; N]>,
    C: aes::cipher::BlockCipherDecrypt
        + aes::cipher::BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
{
    let k: [u8; N] = kek
        .try_into()
        .map_err(|_| "a transient key's size".to_string())?;
    aes_kw::AesKwp::<C>::new((&k).into())
        .unwrap_key(wrapped, buf)
        .map(<[u8]>::to_vec)
        .map_err(|_| "Key Vault's release: the key does not unwrap (AES-KWP)".to_string())
}

/// `plain` wrapped as Key Vault's `enc` wraps a released key to `n`, `e`
/// (for the stand-ins): a transient AES-256 key by RSA-OAEP, `plain` by
/// AES-KWP under it.
pub fn wrap_for(n: &[u8], e: &[u8], enc: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    let mut kek = [0u8; 32];
    getrandom::fill(&mut kek).map_err(|e| e.to_string())?;
    let mut out = crate::ephemeral::seal(n, e, hash_of(enc)?, &kek)?;
    let mut buf = vec![0u8; plain.len().div_ceil(8) * 8 + 8];
    let w = aes_kw::KwpAes256::new(&kek.into())
        .wrap_key(plain, &mut buf)
        .map_err(|e| format!("AES-KWP: {e}"))?;
    out.extend_from_slice(w);
    kek.fill(0);
    Ok(out)
}
