// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! CMS EnvelopedData (RFC 5652 §6), as AWS KMS answers a `Decrypt` for an
//! attested enclave (`CiphertextForRecipient`): the content key wrapped by
//! RSAES-OAEP with SHA-256 to the attestation document's public key
//! (`KeyTransRecipientInfo`), the content encrypted by AES-256-CBC.
//! (AWS's pages say only "encrypted with the public key from the
//! attestation document"; the CMS form is the Nitro SDK's, PLAN.md §M26
//! A2 — to be checked on an enclave.)  DER and BER's indefinite lengths
//! are both read.

#[cfg(any(test, feature = "mock"))]
use aes::cipher::BlockModeEncrypt;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeDecrypt, KeyIvInit};

use crate::ephemeral::{Ephemeral, Oaeps};

/// `1.2.840.113549.1.7.3`, envelopedData.
const ENVELOPED: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03];
/// `1.2.840.113549.1.7.1`, data.
#[cfg(any(test, feature = "mock"))]
const DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
/// `1.2.840.113549.1.1.7`, RSAES-OAEP.
const OAEP: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x07];
/// `2.16.840.1.101.3.4.1.42`, aes256-CBC.
const AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];

/// One element: its tag, and its content (for an indefinite length, up
/// to its end-of-contents).
struct Tlv<'a> {
    tag: u8,
    content: &'a [u8],
}

/// The element at the start of `b`, and what follows it.
fn tlv(b: &[u8]) -> Result<(Tlv<'_>, &[u8]), String> {
    let bad = || "not CMS: an element cut short".to_string();
    let (&tag, rest) = b.split_first().ok_or_else(bad)?;
    if tag & 0x1f == 0x1f {
        return Err("not CMS: a tag of more than one byte".into());
    }
    let (&l, rest) = rest.split_first().ok_or_else(bad)?;
    if l == 0x80 {
        // Indefinite (BER): children until 00 00.
        if tag & 0x20 == 0 {
            return Err("not CMS: an indefinite length on a primitive".into());
        }
        let mut at = rest;
        loop {
            if at.starts_with(&[0, 0]) {
                let used = rest.len() - at.len();
                return Ok((
                    Tlv {
                        tag,
                        content: &rest[..used],
                    },
                    &at[2..],
                ));
            }
            let (_, next) = tlv(at)?;
            at = next;
        }
    }
    let (len, rest) = if l < 0x80 {
        (l as usize, rest)
    } else {
        let n = (l & 0x7f) as usize;
        if n > 4 || rest.len() < n {
            return Err(bad());
        }
        let len = rest[..n].iter().fold(0usize, |a, &d| (a << 8) | d as usize);
        (len, &rest[n..])
    };
    if rest.len() < len {
        return Err(bad());
    }
    Ok((
        Tlv {
            tag,
            content: &rest[..len],
        },
        &rest[len..],
    ))
}

/// The elements of `b` in turn.
fn children(mut b: &[u8]) -> Result<Vec<Tlv<'_>>, String> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let (t, rest) = tlv(b)?;
        out.push(t);
        b = rest;
    }
    Ok(out)
}

/// An OCTET STRING's bytes, primitive or (BER) constructed of pieces.
fn octets(t: &Tlv<'_>) -> Result<Vec<u8>, String> {
    if t.tag & 0x20 == 0 {
        return Ok(t.content.to_vec());
    }
    let mut out = Vec::new();
    for c in children(t.content)? {
        out.extend(octets(&c)?);
    }
    Ok(out)
}

fn expect<'a>(t: Option<&'a Tlv<'a>>, tag: u8, what: &str) -> Result<&'a Tlv<'a>, String> {
    match t {
        Some(t) if t.tag == tag => Ok(t),
        _ => Err(format!("not CMS EnvelopedData: no {what}")),
    }
}

/// The content of EnvelopedData `der`, its key unwrapped by `key`.
pub fn open(key: &Ephemeral, der: &[u8]) -> Result<Vec<u8>, String> {
    let (info, _) = tlv(der)?;
    let info = children(expect(Some(&info), 0x30, "ContentInfo")?.content)?;
    let oid = expect(info.first(), 0x06, "content type")?;
    if oid.content != ENVELOPED {
        return Err("not CMS EnvelopedData: another content type".into());
    }
    let explicit = expect(info.get(1), 0xa0, "content")?;
    let (env, _) = tlv(explicit.content)?;
    let env = children(expect(Some(&env), 0x30, "EnvelopedData")?.content)?;
    // version, [0] originatorInfo?, recipientInfos SET, encryptedContentInfo.
    let mut i = 1;
    if env.get(i).is_some_and(|t| t.tag == 0xa0) {
        i += 1;
    }
    let recipients = children(expect(env.get(i), 0x31, "recipientInfos")?.content)?;
    let content_info = children(expect(env.get(i + 1), 0x30, "encryptedContentInfo")?.content)?;

    let mut cek = None;
    for r in recipients.iter().filter(|r| r.tag == 0x30) {
        // KeyTransRecipientInfo: version, rid, keyEncryptionAlgorithm, encryptedKey.
        let f = children(r.content)?;
        let alg = match f.get(2) {
            Some(a) if a.tag == 0x30 => children(a.content)?,
            _ => continue,
        };
        if alg
            .first()
            .is_none_or(|o| o.tag != 0x06 || o.content != OAEP)
        {
            continue;
        }
        let Some(wrapped) = f.get(3).filter(|w| w.tag == 0x04) else {
            continue;
        };
        if let Ok(k) = key.open(Oaeps::Sha256, &octets(wrapped)?) {
            cek = Some(k);
            break;
        }
    }
    let mut cek =
        cek.ok_or("CMS: no recipient's key opens with this TEE's key (RSAES-OAEP SHA-256)")?;

    let alg = children(expect(content_info.get(1), 0x30, "contentEncryptionAlgorithm")?.content)?;
    if alg.first().is_none_or(|o| o.content != AES256_CBC) {
        cek.fill(0);
        return Err("CMS: content encrypted by other than AES-256-CBC".into());
    }
    let iv = octets(expect(alg.get(1), 0x04, "the IV")?)?;
    let body = match content_info.get(2) {
        Some(t) if t.tag == 0x80 => t.content.to_vec(),
        Some(t) if t.tag == 0xa0 => {
            let mut out = Vec::new();
            for c in children(t.content)? {
                out.extend(octets(&c)?);
            }
            out
        }
        _ => return Err("not CMS EnvelopedData: no encryptedContent".into()),
    };
    let (Ok(k), Ok(iv)) = (
        <[u8; 32]>::try_from(&cek[..]),
        <[u8; 16]>::try_from(&iv[..]),
    ) else {
        cek.fill(0);
        return Err("CMS: a content key or IV of the wrong size".into());
    };
    cek.fill(0);
    let mut buf = body;
    let plain = cbc::Decryptor::<aes::Aes256>::new(&k.into(), &iv.into())
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map(<[u8]>::to_vec)
        .map_err(|_| "CMS: the content does not decrypt".to_string());
    buf.fill(0);
    plain
}

/// DER of tag `tag` around `content`.
#[cfg(any(test, feature = "mock"))]
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let bytes: Vec<u8> = n
            .to_be_bytes()
            .into_iter()
            .skip_while(|&b| b == 0)
            .collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

/// EnvelopedData of `plain` to the RSA key `n`, `e`, as KMS makes it
/// (for the stand-ins): an RSAES-OAEP SHA-256 recipient by a subject key
/// identifier, AES-256-CBC.
#[cfg(any(test, feature = "mock"))]
pub fn seal(n: &[u8], e: &[u8], plain: &[u8]) -> Result<Vec<u8>, String> {
    let mut cek = [0u8; 32];
    let mut iv = [0u8; 16];
    getrandom::fill(&mut cek).map_err(|e| e.to_string())?;
    getrandom::fill(&mut iv).map_err(|e| e.to_string())?;
    let wrapped = crate::ephemeral::seal(n, e, Oaeps::Sha256, &cek)?;
    let mut buf = vec![0u8; (plain.len() / 16 + 1) * 16];
    buf[..plain.len()].copy_from_slice(plain);
    let body = cbc::Encryptor::<aes::Aes256>::new(&cek.into(), &iv.into())
        .encrypt_padded::<Pkcs7>(&mut buf, plain.len())
        .map_err(|_| "CBC padding".to_string())?
        .to_vec();
    // RSAES-OAEP-params naming SHA-256 and MGF1 with SHA-256.
    let sha256 = der(
        0x30,
        &der(
            0x06,
            &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01],
        ),
    );
    let mgf1 = [
        der(
            0x06,
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x08],
        ),
        sha256.clone(),
    ]
    .concat();
    let params = der(
        0x30,
        &[der(0xa0, &sha256), der(0xa1, &der(0x30, &mgf1))].concat(),
    );
    let ktri = der(
        0x30,
        &[
            der(0x02, &[2]),
            der(0x80, &nucleus_crypto::sha256(n)[..20]),
            der(0x30, &[der(0x06, OAEP), params].concat()),
            der(0x04, &wrapped),
        ]
        .concat(),
    );
    let eci = der(
        0x30,
        &[
            der(0x06, DATA),
            der(0x30, &[der(0x06, AES256_CBC), der(0x04, &iv)].concat()),
            der(0x80, &body),
        ]
        .concat(),
    );
    let env = der(0x30, &[der(0x02, &[2]), der(0x31, &ktri), eci].concat());
    Ok(der(0x30, &[der(0x06, ENVELOPED), der(0xa0, &env)].concat()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sealed to a TEE's key, opened by it alone; BER's indefinite
    /// lengths read as DER's; a byte changed refused.
    #[test]
    fn enveloped_data() {
        let k = Ephemeral::with_bits(2048).unwrap();
        let (n, e) = k.n_e();
        let ct = seal(&n, &e, &[0x5a; 32]).unwrap();
        assert_eq!(open(&k, &ct).unwrap(), [0x5a; 32]);
        let other = Ephemeral::with_bits(2048).unwrap();
        assert!(open(&other, &ct).is_err());
        // The content is AES-CBC, unauthenticated (as CMS has it): a byte
        // changed in the last block decrypts to a random pad, valid one
        // time in about 256.  One changed in the block before changes the
        // pad's last byte alone — 32 bytes pad with a whole block of 0x10,
        // made 0x11 here — so it is refused every time.
        let mut bad = ct.clone();
        let last = bad.len() - 1;
        bad[last - 16] ^= 1;
        assert!(open(&k, &bad).is_err());
        assert!(open(&k, b"\x30\x03\x06\x01\x00").is_err());
        assert!(open(&k, b"").is_err());

        // The outer ContentInfo with an indefinite length.
        let (info, _) = tlv(&ct).unwrap();
        let mut ber = vec![0x30, 0x80];
        ber.extend_from_slice(info.content);
        ber.extend_from_slice(&[0, 0]);
        assert_eq!(open(&k, &ber).unwrap(), [0x5a; 32]);
    }
}
