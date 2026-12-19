// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `--root-kms attested-aws-kms:<key>` (PLAN.md §M26 A2b): the keyring's
//! data keys wrapped by AWS KMS's `Encrypt` under a symmetric key, as
//! `nucleus-aws-kms` wraps them, and unwrapped only inside a Nitro
//! enclave whose measurement the key's policy names.  Each unwrap makes a
//! key ([`Ephemeral`]), asks the Nitro Secure Module for an attestation
//! document carrying it (`public_key`), and calls `Decrypt` with
//! `Recipient {AttestationDocument, KeyEncryptionAlgorithm:
//! RSAES_OAEP_SHA_256}`; KMS checks the document's signature and the
//! policy's `kms:RecipientAttestation:ImageSha384` / `:PCR<n>` conditions,
//! and answers `CiphertextForRecipient` — the data key encrypted to that
//! key — and no `Plaintext`.  An answer with a `Plaintext` is refused: the
//! key would have left KMS unbound to the enclave.
//!
//! Credentials and endpoint as `nucleus-aws-kms` takes them.  An enclave
//! has no network of its own: KMS is reached through a vsock proxy on the
//! parent, its local end named by `AWS_ENDPOINT_URL_KMS`.

use std::sync::Arc;

use nucleus_aws_kms::AwsKms;
use nucleus_server::keyring::{Key, KeyProvider};
use nucleus_sql::ext::base64_decode;
use serde_json::json;

use crate::ephemeral::{BITS, Ephemeral};
use crate::tee::{self, Tee};

/// The key policy's algorithm for the recipient.
pub const KEY_ENCRYPTION: &str = "RSAES_OAEP_SHA_256";

/// The KMS key `uri` names (`<key>[?tee=…]`), with the environment's
/// credentials, unwrapping in this machine's enclave.
pub fn open(uri: &str) -> Result<Arc<dyn KeyProvider>, String> {
    let (key, opts) = crate::options(uri);
    crate::only(&opts, &["tee"], &format!("attested-aws-kms:{uri}"))?;
    let tee = tee::find(crate::option(&opts, "tee"))?;
    let kms = AwsKms::new(key, |k| std::env::var(k).ok())?;
    Ok(Arc::new(AttestedAwsKms::new(kms, tee)))
}

/// A KMS key whose data keys open only in an attested enclave.
pub struct AttestedAwsKms {
    kms: AwsKms,
    tee: Arc<dyn Tee>,
    bits: usize,
}

impl std::fmt::Debug for AttestedAwsKms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttestedAwsKms")
            .field("arn", &self.kms.arn())
            .finish_non_exhaustive()
    }
}

impl AttestedAwsKms {
    /// `kms`'s key, unwrapping in `tee`.
    pub fn new(kms: AwsKms, tee: Arc<dyn Tee>) -> Self {
        Self {
            kms,
            tee,
            bits: BITS,
        }
    }

    /// With keys of `bits` made for each unwrap (tests make smaller ones).
    pub fn with_bits(mut self, bits: usize) -> Self {
        self.bits = bits;
        self
    }
}

impl KeyProvider for AttestedAwsKms {
    fn id(&self) -> String {
        format!("attested-aws-kms:{}", self.kms.arn())
    }

    fn kind(&self) -> String {
        format!("{}{}", crate::KIND, self.tee.platform().name())
    }

    fn describe(&self) -> String {
        format!(
            "{}, released to this enclave by attestation",
            self.kms.describe()
        )
    }

    fn wrap(&self, purpose: &str, dek: &Key) -> Result<Vec<u8>, String> {
        self.kms.wrap(purpose, dek)
    }

    fn unwrap(&self, purpose: &str, blob: &[u8]) -> Result<Key, String> {
        let key = Ephemeral::with_bits(self.bits)?;
        let doc = self.tee.report(&[], Some(&key.spki_der()))?;
        let r = self.kms.call(
            "Decrypt",
            &json!({
                "KeyId": self.kms.arn(),
                "CiphertextBlob": crate::b64(blob),
                "EncryptionContext": AwsKms::context(purpose),
                "Recipient": {
                    "KeyEncryptionAlgorithm": KEY_ENCRYPTION,
                    "AttestationDocument": crate::b64(&doc.bytes),
                },
            }),
        )?;
        if r["Plaintext"].as_str().is_some_and(|p| !p.is_empty()) {
            return Err(format!(
                "KMS's Decrypt of {} answered in the clear, not to the enclave's key",
                self.kms.arn()
            ));
        }
        let ct = r["CiphertextForRecipient"]
            .as_str()
            .and_then(base64_decode)
            .ok_or("KMS's Decrypt answered without CiphertextForRecipient")?;
        let mut plain = crate::cms::open(&key, &ct)?;
        let bytes: Result<[u8; 32], _> = plain.as_slice().try_into();
        plain.fill(0);
        let mut bytes =
            bytes.map_err(|_| format!("KMS released {} bytes, not a key's 32", plain.len()))?;
        let k = Key::new(bytes);
        bytes.fill(0);
        Ok(k)
    }
}
