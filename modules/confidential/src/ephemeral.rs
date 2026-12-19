// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The key made inside the TEE for one release (PLAN.md §M26 A2a): an
//! RSA key whose public half the evidence binds and the service wraps
//! its answer to; its private half never leaves this process and is
//! dropped (zeroed) after the one answer is opened.

use rsa::traits::PublicKeyParts;
use rsa::{Oaep, PrivateKey};
use serde_json::{Value, json};

use crate::b64url;

/// The size of the keys made (RSA's default: 128-bit strength).
pub const BITS: usize = 3072;

/// One release's key.
pub struct Ephemeral {
    key: PrivateKey,
}

impl std::fmt::Debug for Ephemeral {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ephemeral({} bits)", self.key.size() * 8)
    }
}

/// Which hash RSA-OAEP uses (its mask too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oaeps {
    /// SHA-1 (Key Vault's `CKM_RSA_AES_KEY_WRAP`).
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
}

impl Ephemeral {
    /// A new key of [`BITS`].
    pub fn new() -> Result<Self, String> {
        Self::with_bits(BITS)
    }

    /// A new key of `bits` (tests make smaller ones, faster).
    pub fn with_bits(bits: usize) -> Result<Self, String> {
        let mut rng = getrandom::SysRng;
        let key = PrivateKey::new(&mut rng, bits).map_err(|e| format!("an RSA key: {e}"))?;
        Ok(Self { key })
    }

    /// The modulus's length in bytes (an RSA ciphertext's).
    pub fn size(&self) -> usize {
        self.key.size()
    }

    /// The public key as DER SubjectPublicKeyInfo.
    pub fn spki_der(&self) -> Vec<u8> {
        use rsa::pkcs8::EncodePublicKey;
        self.key
            .to_public_key()
            .to_public_key_der()
            .map(|d| d.as_bytes().to_vec())
            .unwrap_or_default()
    }

    /// The modulus and the exponent, big-endian.
    pub fn n_e(&self) -> (Vec<u8>, Vec<u8>) {
        (self.key.n_bytes().to_vec(), self.key.e_bytes().to_vec())
    }

    /// The public key as a JWK (RFC 7517): `kty` RSA, `n`, `e`, and `alg`.
    pub fn jwk(&self, alg: &str) -> Value {
        let (n, e) = self.n_e();
        json!({ "kty": "RSA", "alg": alg, "n": b64url(&n), "e": b64url(&e) })
    }

    /// `ciphertext` opened by RSA-OAEP with `hash`.
    pub fn open(&self, hash: Oaeps, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let r = match hash {
            Oaeps::Sha1 => self.key.decrypt(Oaep::<sha1::Sha1>::new(), ciphertext),
            Oaeps::Sha256 => self.key.decrypt(Oaep::<sha2::Sha256>::new(), ciphertext),
            Oaeps::Sha384 => self.key.decrypt(Oaep::<sha2::Sha384>::new(), ciphertext),
        };
        r.map_err(|_| "what was wrapped to this TEE's key does not open with it".to_string())
    }
}

/// `plain` wrapped by RSA-OAEP with `hash` to the public key `n`, `e`
/// (big-endian) — what the services do; for the stand-ins.
pub fn seal(n: &[u8], e: &[u8], hash: Oaeps, plain: &[u8]) -> Result<Vec<u8>, String> {
    let n = rsa::BoxedUint::from_be_slice_vartime(n);
    let e = rsa::BoxedUint::from_be_slice_vartime(e);
    let k = rsa::PublicKey::new(n, e).map_err(|e| format!("an RSA public key: {e}"))?;
    let mut rng = getrandom::SysRng;
    let r = match hash {
        Oaeps::Sha1 => k.encrypt(&mut rng, Oaep::<sha1::Sha1>::new(), plain),
        Oaeps::Sha256 => k.encrypt(&mut rng, Oaep::<sha2::Sha256>::new(), plain),
        Oaeps::Sha384 => k.encrypt(&mut rng, Oaep::<sha2::Sha384>::new(), plain),
    };
    r.map_err(|e| format!("RSA-OAEP: {e}"))
}

/// The modulus and exponent of DER SubjectPublicKeyInfo `der`.
pub fn spki_n_e(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    use rsa::pkcs8::DecodePublicKey;
    let k = rsa::PublicKey::from_public_key_der(der).map_err(|e| format!("a public key: {e}"))?;
    Ok((k.n_bytes().to_vec(), k.e_bytes().to_vec()))
}

/// `n` and `e` of a JWK (base64url), for the stand-ins.
pub fn jwk_n_e(jwk: &Value) -> Result<(Vec<u8>, Vec<u8>), String> {
    let get = |k: &str| {
        jwk[k]
            .as_str()
            .and_then(crate::b64url_decode)
            .ok_or_else(|| format!("a JWK without {k}"))
    };
    Ok((get("n")?, get("e")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sealed to the key's public half by each hash, opened by the same
    /// hash only; its SPKI and JWK give the same key back.
    #[test]
    fn sealed_to_the_key() {
        let k = Ephemeral::with_bits(2048).unwrap();
        assert_eq!(k.size(), 256);
        let (n, e) = k.n_e();
        assert_eq!(spki_n_e(&k.spki_der()).unwrap(), (n.clone(), e.clone()));
        assert_eq!(
            jwk_n_e(&k.jwk("RSA-OAEP-256")).unwrap(),
            (n.clone(), e.clone())
        );
        for h in [Oaeps::Sha1, Oaeps::Sha256, Oaeps::Sha384] {
            let ct = seal(&n, &e, h, b"a root key").unwrap();
            assert_eq!(k.open(h, &ct).unwrap(), b"a root key");
        }
        let ct = seal(&n, &e, Oaeps::Sha256, b"x").unwrap();
        assert!(k.open(Oaeps::Sha1, &ct).is_err());
        let other = Ephemeral::with_bits(2048).unwrap();
        assert!(other.open(Oaeps::Sha256, &ct).is_err());
    }
}
