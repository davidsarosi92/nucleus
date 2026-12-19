// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Decompressors, each written from its format's specification (Zstandard
//! excepted: the `ruzstd` crate).  Every one is told the size its output
//! must have, never writes past it, and fails on input that does not
//! give exactly that.

pub mod deflate;
pub mod lz4;
pub mod snappy;

use crate::{Result, corrupt, unsupported};

/// A compression codec (Parquet's `CompressionCodec`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// None.
    Uncompressed,
    /// Snappy.
    Snappy,
    /// gzip (RFC 1952), one or more members.
    Gzip,
    /// LZO: not supported.
    Lzo,
    /// Brotli: not supported.
    Brotli,
    /// The deprecated LZ4 of Hadoop: LZ4 blocks in Hadoop's framing (or,
    /// from some writers, a bare block).
    Lz4Hadoop,
    /// Zstandard (RFC 8878).
    Zstd,
    /// The LZ4 block format, without framing.
    Lz4Raw,
}

impl Codec {
    /// The codec of Parquet's enum value.
    pub fn from_parquet(v: i32) -> Result<Codec> {
        Ok(match v {
            0 => Codec::Uncompressed,
            1 => Codec::Snappy,
            2 => Codec::Gzip,
            3 => Codec::Lzo,
            4 => Codec::Brotli,
            5 => Codec::Lz4Hadoop,
            6 => Codec::Zstd,
            7 => Codec::Lz4Raw,
            v => return Err(unsupported(format!("compression codec {v}"))),
        })
    }

    /// The codec's name.
    pub fn name(self) -> &'static str {
        match self {
            Codec::Uncompressed => "UNCOMPRESSED",
            Codec::Snappy => "SNAPPY",
            Codec::Gzip => "GZIP",
            Codec::Lzo => "LZO",
            Codec::Brotli => "BROTLI",
            Codec::Lz4Hadoop => "LZ4",
            Codec::Zstd => "ZSTD",
            Codec::Lz4Raw => "LZ4_RAW",
        }
    }
}

/// `input` decompressed by `codec`: exactly `len` bytes.
pub fn decompress(codec: Codec, input: &[u8], len: usize) -> Result<Vec<u8>> {
    let out = match codec {
        Codec::Uncompressed => input.to_vec(),
        Codec::Snappy => snappy::decompress(input, len)?,
        Codec::Gzip => deflate::gunzip(input, len)?,
        Codec::Lz4Raw => lz4::decompress_block(input, len)?,
        Codec::Lz4Hadoop => lz4::decompress_hadoop(input, len)?,
        Codec::Zstd => zstd(input, len)?,
        Codec::Lzo | Codec::Brotli => {
            return Err(unsupported(format!(
                "compression codec {} (UNCOMPRESSED, SNAPPY, GZIP, LZ4, LZ4_RAW and ZSTD are)",
                codec.name()
            )));
        }
    };
    if out.len() != len {
        return Err(corrupt(format!(
            "{} data decompressed to {} bytes, not {len}",
            codec.name(),
            out.len()
        )));
    }
    Ok(out)
}

fn zstd(input: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    let mut dec = ruzstd::decoding::FrameDecoder::new();
    let n = dec
        .decode_all(input, &mut out)
        .map_err(|e| corrupt(format!("ZSTD: {e}")))?;
    out.truncate(n);
    Ok(out)
}

/// A Zstandard frame of a size not known before: at most `limit` bytes.
pub fn zstd_up_to(input: &[u8], limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut src = input;
    let dec = ruzstd::decoding::StreamingDecoder::new(&mut src)
        .map_err(|e| corrupt(format!("ZSTD: {e}")))?;
    let mut out = Vec::new();
    dec.take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| corrupt(format!("ZSTD: {e}")))?;
    if out.len() > limit {
        return Err(corrupt("ZSTD: more than the limit"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_codecs_say_so() {
        for c in [Codec::Lzo, Codec::Brotli] {
            match decompress(c, b"x", 1) {
                Err(crate::Error::Unsupported(m)) => assert!(m.contains(c.name())),
                other => panic!("{other:?}"),
            }
        }
        assert!(Codec::from_parquet(99).is_err());
    }

    #[test]
    fn zstd_round_trip() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let packed = ruzstd::encoding::compress_to_vec(
            &data[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_eq!(decompress(Codec::Zstd, &packed, data.len()).unwrap(), data);
        assert!(decompress(Codec::Zstd, &packed, data.len() - 1).is_err());
        assert!(decompress(Codec::Zstd, &packed, data.len() + 1).is_err());
        // Two frames, one after the other.
        let mut two = packed.clone();
        two.extend_from_slice(&packed);
        let mut want = data.clone();
        want.extend_from_slice(&data);
        assert_eq!(decompress(Codec::Zstd, &two, want.len()).unwrap(), want);
    }

    #[test]
    fn uncompressed_must_have_the_size() {
        assert_eq!(decompress(Codec::Uncompressed, b"abc", 3).unwrap(), b"abc");
        assert!(decompress(Codec::Uncompressed, b"abc", 4).is_err());
    }
}
