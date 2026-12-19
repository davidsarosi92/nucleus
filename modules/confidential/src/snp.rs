// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! AMD SEV-SNP's attestation report (the SEV-SNP firmware ABI
//! specification's `ATTESTATION_REPORT`, 1184 bytes) and the certificate
//! table beside it (the GHCB specification's: GUID, offset, length
//! entries ending in a zero one), as the services want them: the raw
//! report for Azure Attestation, the `sev` crate's serde form for
//! Trustee (PLAN.md §M26 A2: a JSON object of the report's fields, byte
//! arrays as arrays of numbers).

use serde_json::{Value, json};

/// The report's length.
pub const LEN: usize = 1184;
/// Where `REPORT_DATA` is (64 bytes).
pub const REPORT_DATA: usize = 0x50;
/// Where `MEASUREMENT` is (48 bytes).
pub const MEASUREMENT: usize = 0x90;
/// Where `HOST_DATA` is (32 bytes).
pub const HOST_DATA: usize = 0xc0;
/// Where the signature is (`R`, `S`: 72 bytes each, little-endian).
pub const SIGNATURE: usize = 0x2a0;

/// The table's GUIDs (in the byte order they are stored in) and the
/// certificates' names.
const CERTS: [(&str, [u8; 16]); 4] = [
    (
        "ARK",
        guid(
            0xc0b406a4,
            0xa803,
            0x4952,
            [0x97, 0x43, 0x3f, 0xb6, 0x01, 0x4c, 0xd0, 0xae],
        ),
    ),
    (
        "ASK",
        guid(
            0x4ab7b379,
            0xbbac,
            0x4fe4,
            [0xa0, 0x2f, 0x05, 0xae, 0xf3, 0x27, 0xc7, 0x82],
        ),
    ),
    (
        "VCEK",
        guid(
            0x63da758d,
            0xe664,
            0x4564,
            [0xad, 0xc5, 0xf4, 0xb9, 0x3b, 0xe8, 0xac, 0xcd],
        ),
    ),
    (
        "VLEK",
        guid(
            0xa8074bc2,
            0xa25a,
            0x483e,
            [0xaa, 0xe6, 0x39, 0xc0, 0x45, 0xa0, 0xb8, 0xa1],
        ),
    ),
];

/// A GUID's 16 bytes as stored (the first three fields little-endian).
const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// A stored GUID's bytes in RFC 4122's order (big-endian fields).
fn be(g: &[u8; 16]) -> [u8; 16] {
    let mut b = *g;
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

fn u32_at(r: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(r[at..at + 4].try_into().unwrap_or_default())
}

fn u64_at(r: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(r[at..at + 8].try_into().unwrap_or_default())
}

fn bytes(r: &[u8], at: usize, n: usize) -> Value {
    json!(r[at..at + n].to_vec())
}

/// A TCB version's 8 bytes by the chip's family: Zen 5 (`0x1A`, Turin)
/// put the FMC first; Milan and Genoa (`0x19`) do not have one.
fn tcb(r: &[u8], at: usize, family: Option<u8>) -> Value {
    let t = &r[at..at + 8];
    if family == Some(0x1a) {
        json!({ "fmc": t[0], "bootloader": t[1], "tee": t[2], "snp": t[3], "microcode": t[7] })
    } else {
        json!({ "fmc": null, "bootloader": t[0], "tee": t[1], "snp": t[6], "microcode": t[7] })
    }
}

/// Report `r` as the `sev` crate serializes it (Trustee reads that).
pub fn to_json(r: &[u8]) -> Result<Value, String> {
    if r.len() != LEN {
        return Err(format!("an SEV-SNP report of {} bytes, not {LEN}", r.len()));
    }
    let version = u32_at(r, 0);
    let family = (version >= 3).then_some(r[0x188]);
    let opt = |at: usize| {
        if version >= 3 {
            json!(r[at])
        } else {
            Value::Null
        }
    };
    let mit = |at: usize| {
        if version >= 5 {
            json!(u64_at(r, at))
        } else {
            Value::Null
        }
    };
    let ver = |at: usize| json!({ "major": r[at + 2], "minor": r[at + 1], "build": r[at] });
    Ok(json!({
        "version": version,
        "guest_svn": u32_at(r, 0x04),
        "policy": u64_at(r, 0x08),
        "family_id": bytes(r, 0x10, 16),
        "image_id": bytes(r, 0x20, 16),
        "vmpl": u32_at(r, 0x30),
        "sig_algo": u32_at(r, 0x34),
        "current_tcb": tcb(r, 0x38, family),
        "plat_info": u64_at(r, 0x40),
        "key_info": u32_at(r, 0x48),
        "report_data": bytes(r, REPORT_DATA, 64),
        "measurement": bytes(r, MEASUREMENT, 48),
        "host_data": bytes(r, HOST_DATA, 32),
        "id_key_digest": bytes(r, 0xe0, 48),
        "author_key_digest": bytes(r, 0x110, 48),
        "report_id": bytes(r, 0x140, 32),
        "report_id_ma": bytes(r, 0x160, 32),
        "reported_tcb": tcb(r, 0x180, family),
        "cpuid_fam_id": opt(0x188),
        "cpuid_mod_id": opt(0x189),
        "cpuid_step": opt(0x18a),
        "chip_id": bytes(r, 0x1a0, 64),
        "committed_tcb": tcb(r, 0x1e0, family),
        "current": ver(0x1e8),
        "committed": ver(0x1ec),
        "launch_tcb": tcb(r, 0x1f0, family),
        "launch_mit_vector": mit(0x1f8),
        "current_mit_vector": mit(0x200),
        "current_etcb": null,
        "launch_etcb": null,
        "committed_etcb": null,
        "signature": { "r": bytes(r, SIGNATURE, 72), "s": bytes(r, SIGNATURE + 72, 72) },
    }))
}

/// A JSON array of numbers back as bytes (for the stand-ins).
pub fn array(v: &Value) -> Option<Vec<u8>> {
    v.as_array()?
        .iter()
        .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
        .collect()
}

/// The certificates of table `t`: (name, DER), in the table's order;
/// entries of GUIDs not known left out.
pub fn certificates(t: &[u8]) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    loop {
        let e = t
            .get(at..at + 24)
            .ok_or("an SNP certificate table without its end")?;
        if e.iter().all(|&b| b == 0) {
            return Ok(out);
        }
        let off = u32_at(e, 16) as usize;
        let len = u32_at(e, 20) as usize;
        let der = t
            .get(off..off.saturating_add(len))
            .ok_or("an SNP certificate table's entry beyond it")?;
        // Stored as UEFI writes GUIDs, or (some hosts) as RFC 4122 does.
        if let Some((name, _)) = CERTS
            .iter()
            .find(|(_, g)| g[..] == e[..16] || be(g)[..] == e[..16])
        {
            out.push((*name, der.to_vec()));
        }
        at += 24;
    }
}

/// Table `t`'s certificates as the `sev` crate serializes its
/// `CertTableEntry`s.
pub fn certificates_json(t: &[u8]) -> Result<Value, String> {
    Ok(Value::Array(
        certificates(t)?
            .into_iter()
            .map(|(n, d)| json!({ "cert_type": n, "data": d }))
            .collect(),
    ))
}

/// The VCEK's (or VLEK's) chain of table `t` as PEM, the leaf first.
pub fn chain_pem(t: &[u8]) -> Result<String, String> {
    let certs = certificates(t)?;
    if !certs.iter().any(|(n, _)| *n == "VCEK" || *n == "VLEK") {
        return Err("the SNP certificate table has no VCEK or VLEK".into());
    }
    let mut pem = String::new();
    for name in ["VCEK", "VLEK", "ASK", "ARK"] {
        for (_, der) in certs.iter().filter(|(n, _)| *n == name) {
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            let b = crate::b64(der);
            for line in b.as_bytes().chunks(64) {
                pem.push_str(&String::from_utf8_lossy(line));
                pem.push('\n');
            }
            pem.push_str("-----END CERTIFICATE-----\n");
        }
    }
    Ok(pem)
}

/// A certificate table of `certs` (name, DER), for the stand-ins.
pub fn table(certs: &[(&str, &[u8])]) -> Vec<u8> {
    let head = 24 * (certs.len() + 1);
    let mut entries = Vec::new();
    let mut body = Vec::new();
    for (name, der) in certs {
        let g = CERTS
            .iter()
            .find(|(n, _)| n == name)
            .map_or([0xff; 16], |c| c.1);
        entries.extend_from_slice(&g);
        entries.extend_from_slice(&((head + body.len()) as u32).to_le_bytes());
        entries.extend_from_slice(&(der.len() as u32).to_le_bytes());
        body.extend_from_slice(der);
    }
    entries.extend_from_slice(&[0; 24]);
    entries.extend(body);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report's fields where the ABI puts them; the TCB by the chip's
    /// family; a table's certificates found by their GUIDs, the chain
    /// leaf first.
    #[test]
    fn reports_and_tables() {
        let mut r = vec![0u8; LEN];
        r[0] = 3;
        r[REPORT_DATA..REPORT_DATA + 64].fill(0xaa);
        r[MEASUREMENT..MEASUREMENT + 48].fill(0xbb);
        r[0x188] = 0x19;
        r[0x38..0x40].copy_from_slice(&[4, 0, 0, 0, 0, 0, 22, 213]);
        let j = to_json(&r).unwrap();
        assert_eq!(j["version"], 3);
        assert_eq!(array(&j["report_data"]).unwrap(), vec![0xaa; 64]);
        assert_eq!(array(&j["measurement"]).unwrap(), vec![0xbb; 48]);
        assert_eq!(j["current_tcb"]["snp"], 22);
        assert_eq!(j["current_tcb"]["microcode"], 213);
        assert_eq!(j["current_tcb"]["fmc"], Value::Null);
        assert_eq!(j["cpuid_fam_id"], 0x19);
        assert_eq!(j["launch_mit_vector"], Value::Null);
        assert_eq!(array(&j["signature"]["r"]).unwrap().len(), 72);
        r[0x188] = 0x1a;
        assert_eq!(to_json(&r).unwrap()["current_tcb"]["fmc"], 4);
        assert!(to_json(&r[1..]).is_err());

        let t = table(&[("ASK", b"ask"), ("VCEK", b"vcek"), ("ARK", b"ark")]);
        let c = certificates(&t).unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[1], ("VCEK", b"vcek".to_vec()));
        let pem = chain_pem(&t).unwrap();
        let vcek = pem.find(&crate::b64(b"vcek")).unwrap();
        let ark = pem.find(&crate::b64(b"ark")).unwrap();
        assert!(vcek < ark, "{pem}");
        assert_eq!(certificates_json(&t).unwrap()[1]["cert_type"], "VCEK");
        assert!(certificates(&t[..30]).is_err());
        assert!(chain_pem(&table(&[("ARK", b"ark")])).is_err());
    }
}
