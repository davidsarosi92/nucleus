// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Files under nucleus's query layer (PLAN.md §M24): readers of file
//! formats that turn a file's rows into [`nucleus_sql::ext::Value`]s.
//!
//! - [`parquet`]: Apache Parquet, written from its specification
//!   (<https://github.com/apache/parquet-format>) — the footer's Thrift
//!   metadata, data pages v1 and v2, dictionaries, every encoding of the
//!   format but ALP, nested columns (Dremel's levels), statistics, the
//!   page index and split-block Bloom filters.
//! - [`codec`]: the decompressors Parquet's pages need — Snappy, LZ4
//!   (block format, and Hadoop's framing of it), DEFLATE / gzip and
//!   Zstandard of nucleus's own (a `.zst` file read as a stream through
//!   the `ruzstd` crate).
//!
//! Bytes come from a [`ByteSource`]: anything that can read a range by
//! offset — a local file ([`FileSource`]), memory ([`MemSource`]), or an
//! HTTP / S3 object read by ranged GETs (a module's own source).  A reader
//! asks for few, large ranges: the footer with one read from the end, a
//! column chunk with one read.

use std::fmt;
use std::sync::Arc;

pub mod avro;
pub mod codec;
pub mod connect;
pub mod hash;
pub mod parquet;

/// Bytes read by offset: a local file, an HTTP or S3 object (ranges).
///
/// A read past the end is an error ([`std::io::ErrorKind::UnexpectedEof`]).
/// Reads may come from several threads at once.
pub trait ByteSource: Send + Sync {
    /// The source's length in bytes.
    fn len(&self) -> std::io::Result<u64>;

    /// Whether the source is empty.
    fn is_empty(&self) -> std::io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// `len` bytes from `offset`.
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>>;

    /// What changes when the bytes do — a local file's length and time
    /// of change, an object's ETag — so what was read of them may be
    /// kept; `None`: nothing to tell (nothing is kept).
    fn version(&self) -> Option<String> {
        None
    }
}

impl<T: ByteSource + ?Sized> ByteSource for Arc<T> {
    fn len(&self) -> std::io::Result<u64> {
        (**self).len()
    }

    fn version(&self) -> Option<String> {
        (**self).version()
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        (**self).read_at(offset, len)
    }
}

/// A local file as a [`ByteSource`]: positioned reads where the platform
/// has them (Unix, Windows), a seek and a read under a lock elsewhere
/// (WASI).
pub struct FileSource {
    file: std::fs::File,
    #[cfg(not(any(unix, windows)))]
    lock: std::sync::Mutex<()>,
}

impl FileSource {
    /// A source reading `file`.
    pub fn new(file: std::fs::File) -> FileSource {
        FileSource {
            file,
            #[cfg(not(any(unix, windows)))]
            lock: std::sync::Mutex::new(()),
        }
    }

    /// The file at `path`, opened for reading.
    pub fn open(path: impl AsRef<std::path::Path>) -> std::io::Result<FileSource> {
        Ok(FileSource::new(std::fs::File::open(path)?))
    }
}

impl ByteSource for FileSource {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn version(&self) -> Option<String> {
        let m = self.file.metadata().ok()?;
        let t = m
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(format!("{}:{}", m.len(), t.as_nanos()))
    }

    #[cfg(unix)]
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let mut buf = vec![0; len];
        self.file.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }

    #[cfg(windows)]
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        use std::os::windows::fs::FileExt;
        let mut buf = vec![0; len];
        let mut done = 0;
        while done < len {
            match self.file.seek_read(&mut buf[done..], offset + done as u64) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(buf)
    }

    #[cfg(not(any(unix, windows)))]
    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = &self.file;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0; len];
        file.read_exact(&mut buf)?;
        Ok(buf)
    }
}

/// Bytes in memory as a [`ByteSource`] (tests, a file already fetched).
pub struct MemSource(pub Vec<u8>);

impl ByteSource for MemSource {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let start = usize::try_from(offset).map_err(|_| eof())?;
        let end = start.checked_add(len).ok_or_else(eof)?;
        self.0.get(start..end).map(<[u8]>::to_vec).ok_or_else(eof)
    }
}

fn eof() -> std::io::Error {
    std::io::ErrorKind::UnexpectedEof.into()
}

/// What went wrong reading a file.
#[derive(Debug)]
pub enum Error {
    /// The source could not be read.
    Io(std::io::Error),
    /// The file is not what its format says it must be.
    Corrupt(String),
    /// The file uses something this reader does not support (a codec, an
    /// encoding, encryption).
    Unsupported(String),
    /// The caller asked for something the file does not have (a row
    /// group, a column).
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "could not read the file: {e}"),
            Error::Corrupt(m) => write!(f, "corrupt file: {m}"),
            Error::Unsupported(m) => write!(f, "not supported: {m}"),
            Error::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// A result of this crate.
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn corrupt(m: impl Into<String>) -> Error {
    Error::Corrupt(m.into())
}

pub(crate) fn unsupported(m: impl Into<String>) -> Error {
    Error::Unsupported(m.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_source_reads_ranges_and_refuses_past_the_end() {
        let s = MemSource(b"hello".to_vec());
        assert_eq!(s.len().unwrap(), 5);
        assert_eq!(s.read_at(1, 3).unwrap(), b"ell");
        assert_eq!(s.read_at(5, 0).unwrap(), b"");
        assert!(s.read_at(4, 2).is_err());
        assert!(s.read_at(u64::MAX, 1).is_err());
    }

    #[test]
    fn file_source_reads_ranges() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let whole = std::fs::read(&path).unwrap();
        let s = FileSource::open(&path).unwrap();
        assert_eq!(s.len().unwrap(), whole.len() as u64);
        assert_eq!(s.read_at(3, 40).unwrap(), whole[3..43]);
        assert!(s.read_at(whole.len() as u64 - 2, 4).is_err());
    }
}
