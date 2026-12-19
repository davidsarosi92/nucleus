// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Where the evidence comes from: the TEE this process runs in, asked
//! for a report that binds 64 bytes of ours (PLAN.md §M26 A2a).
//!
//! - [`ConfigfsTsm`]: Linux's configfs-tsm (`/sys/kernel/config/tsm/report`,
//!   kernel 6.7 on): a directory made for one report, `inblob` written,
//!   `outblob` read — the SEV-SNP report (`provider` `sev_guest`) or the
//!   TDX quote (`tdx_guest`); `auxblob` holds SNP's certificate table.
//!   `generation` counts the writes to the directory, so a report another
//!   writer's write came between is refused.
//! - [`Nsm`]: the Nitro Secure Module (`/dev/nsm`), whose attestation
//!   document carries the public key the answer is wrapped to.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The kinds of TEE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    /// AMD SEV-SNP.
    Snp,
    /// Intel TDX.
    Tdx,
    /// An AWS Nitro enclave.
    Nitro,
    /// A test's stand-in: never confidential.
    Test,
}

impl Platform {
    /// Its name in a root's kind (`attested:<name>`) and in Trustee's
    /// protocol (`tee`).
    pub fn name(self) -> &'static str {
        match self {
            Platform::Snp => "snp",
            Platform::Tdx => "tdx",
            Platform::Nitro => "nitro",
            Platform::Test => "test",
        }
    }
}

/// What a TEE answered.
#[derive(Clone, Debug)]
pub struct Report {
    /// Which TEE.
    pub platform: Platform,
    /// The report as the TEE gave it: SNP's 1184 bytes, TDX's quote,
    /// Nitro's attestation document (COSE_Sign1).
    pub bytes: Vec<u8>,
    /// What came beside it: SNP's certificate table (GHCB's layout).
    pub aux: Option<Vec<u8>>,
}

/// A TEE that gives reports.
pub trait Tee: Send + Sync {
    /// Which TEE.
    fn platform(&self) -> Platform;

    /// A report binding `data` (at most 64 bytes; SNP's and TDX's report
    /// data, Nitro's `user_data`) and, where the TEE carries one, the
    /// DER public key `public_key` (Nitro's `public_key`).
    fn report(&self, data: &[u8], public_key: Option<&[u8]>) -> Result<Report, String>;
}

/// configfs-tsm's usual place.
pub const TSM: &str = "/sys/kernel/config/tsm/report";
/// The Nitro Secure Module's device.
pub const NSM: &str = "/dev/nsm";

/// The TEE `spec` names (`tsm`, `tsm:<dir>`, `nsm`), else the one this
/// machine has.
pub fn find(spec: Option<&str>) -> Result<Arc<dyn Tee>, String> {
    match spec {
        Some("tsm") => Ok(Arc::new(ConfigfsTsm::new(TSM))),
        Some(s) if s.starts_with("tsm:") => Ok(Arc::new(ConfigfsTsm::new(&s[4..]))),
        Some("nsm") => Ok(Arc::new(Nsm)),
        Some(s) => Err(format!("tee={s}: tsm, tsm:<dir> or nsm")),
        None if Path::new(NSM).exists() => Ok(Arc::new(Nsm)),
        None if Path::new(TSM).is_dir() => Ok(Arc::new(ConfigfsTsm::new(TSM))),
        None => Err(format!(
            "no TEE found: neither {NSM} (a Nitro enclave) nor {TSM} (an SEV-SNP or TDX guest, Linux 6.7 on)"
        )),
    }
}

/// Linux's configfs-tsm.
#[derive(Debug)]
pub struct ConfigfsTsm {
    dir: PathBuf,
}

impl ConfigfsTsm {
    /// configfs-tsm's report directory at `dir`.
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
        }
    }

    /// A new entry's path: one per request, so two never share one.
    fn entry(&self) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        self.dir.join(format!(
            "nucleus-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// One report from the entry `entry` (made): `inblob` written, the
    /// report read, the generation the same before and after the read.
    pub fn request_in(entry: &Path, inblob: &[u8]) -> Result<Report, String> {
        let at = |f: &str| entry.join(f);
        let read = |f: &str| std::fs::read(at(f)).map_err(|e| format!("{}: {e}", at(f).display()));
        let generation = || -> Result<u64, String> {
            String::from_utf8_lossy(&read("generation")?)
                .trim()
                .parse()
                .map_err(|_| format!("{}: not a number", at("generation").display()))
        };
        std::fs::write(at("inblob"), inblob)
            .map_err(|e| format!("{}: {e}", at("inblob").display()))?;
        let before = generation()?;
        let bytes = read("outblob")?;
        let provider = String::from_utf8_lossy(&read("provider")?)
            .trim()
            .to_string();
        let aux = read("auxblob").ok().filter(|a| !a.is_empty());
        if generation()? != before {
            return Err(format!(
                "{}: written by another while read (generation {before} changed): ask again",
                entry.display()
            ));
        }
        let platform = match provider.as_str() {
            "sev_guest" => Platform::Snp,
            "tdx_guest" => Platform::Tdx,
            p => {
                return Err(format!(
                    "{}: provider {p}, not sev_guest or tdx_guest",
                    entry.display()
                ));
            }
        };
        Ok(Report {
            platform,
            bytes,
            aux,
        })
    }
}

impl Tee for ConfigfsTsm {
    /// The provider of an entry made to see, and removed (SNP if none can
    /// be made: the report then says why).
    fn platform(&self) -> Platform {
        let entry = self.entry();
        if std::fs::create_dir(&entry).is_err() {
            return Platform::Snp;
        }
        let p = std::fs::read_to_string(entry.join("provider")).unwrap_or_default();
        let _ = std::fs::remove_dir(&entry);
        match p.trim() {
            "tdx_guest" => Platform::Tdx,
            _ => Platform::Snp,
        }
    }

    fn report(&self, data: &[u8], _public_key: Option<&[u8]>) -> Result<Report, String> {
        if data.len() > 64 {
            return Err(format!("{} bytes of report data, more than 64", data.len()));
        }
        let entry = self.entry();
        std::fs::create_dir(&entry).map_err(|e| {
            format!(
                "{}: {e} (configfs-tsm needs Linux 6.7 on, in an SEV-SNP or TDX guest)",
                entry.display()
            )
        })?;
        let r = Self::request_in(&entry, data);
        // configfs removes its entries by rmdir alone.
        let _ = std::fs::remove_dir(&entry);
        r
    }
}

/// The Nitro Secure Module.
#[derive(Debug)]
pub struct Nsm;

impl Tee for Nsm {
    fn platform(&self) -> Platform {
        Platform::Nitro
    }

    #[cfg(target_os = "linux")]
    fn report(&self, data: &[u8], public_key: Option<&[u8]>) -> Result<Report, String> {
        use aws_nitro_enclaves_nsm_api::api::{Request, Response};
        use aws_nitro_enclaves_nsm_api::driver;
        use serde_bytes::ByteBuf;
        let fd = driver::nsm_init();
        if fd < 0 {
            return Err(format!("{NSM}: not opened (not inside a Nitro enclave?)"));
        }
        let r = driver::nsm_process_request(
            fd,
            Request::Attestation {
                user_data: (!data.is_empty()).then(|| ByteBuf::from(data.to_vec())),
                nonce: None,
                public_key: public_key.map(|k| ByteBuf::from(k.to_vec())),
            },
        );
        driver::nsm_exit(fd);
        match r {
            Response::Attestation { document } => Ok(Report {
                platform: Platform::Nitro,
                bytes: document,
                aux: None,
            }),
            Response::Error(e) => Err(format!("the Nitro Secure Module: {e:?}")),
            _ => Err("the Nitro Secure Module answered something else".into()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn report(&self, _data: &[u8], _public_key: Option<&[u8]>) -> Result<Report, String> {
        Err(format!("{NSM}: Nitro enclaves run Linux"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// configfs-tsm's files as the kernel leaves them: the report read
    /// and its provider named; a provider not known refused; no configfs
    /// said so.
    #[test]
    fn configfs_tsm_entries() {
        let d = std::env::temp_dir().join(format!("nucleus-tsm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = d.join("entry");
        std::fs::create_dir_all(&e).unwrap();
        std::fs::write(e.join("outblob"), [7u8; 1184]).unwrap();
        std::fs::write(e.join("provider"), "sev_guest\n").unwrap();
        std::fs::write(e.join("generation"), "1\n").unwrap();
        std::fs::write(e.join("auxblob"), [1u8; 8]).unwrap();
        let r = ConfigfsTsm::request_in(&e, &[9; 64]).unwrap();
        assert_eq!(r.platform, Platform::Snp);
        assert_eq!(r.bytes.len(), 1184);
        assert_eq!(r.aux.as_deref(), Some(&[1u8; 8][..]));
        assert_eq!(std::fs::read(e.join("inblob")).unwrap(), [9; 64]);

        std::fs::write(e.join("provider"), "tdx_guest\n").unwrap();
        assert_eq!(
            ConfigfsTsm::request_in(&e, b"x").unwrap().platform,
            Platform::Tdx
        );
        std::fs::write(e.join("provider"), "other\n").unwrap();
        let err = ConfigfsTsm::request_in(&e, b"x").unwrap_err();
        assert!(err.contains("provider other"), "{err}");

        let none = ConfigfsTsm::new(d.join("absent"));
        let err = none.report(&[0; 64], None).unwrap_err();
        assert!(err.contains("configfs-tsm"), "{err}");
        assert!(none.report(&[0; 65], None).unwrap_err().contains("64"));
        assert!(find(Some("other")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
