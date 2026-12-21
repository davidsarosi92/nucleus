// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The decompressors a Parquet page, an Avro block or a compressed file
//! is read with (`nucleus-files`'s `codec`), on bytes from any file: an
//! error, or exactly the size asked for — never a panic, never more.  A
//! Zstandard frame read also as the `ruzstd` crate reads it: where both
//! read it, the same bytes.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nucleus_files::codec::{self, Codec};

/// The most a size not known before may be.
const LIMIT: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let Some((&[mode, a, b, c], input)) = data.split_first_chunk::<4>() else {
        return;
    };
    let len = (usize::from(a) | usize::from(b) << 8 | usize::from(c) << 16).min(LIMIT);
    let codecs = [
        Codec::Snappy,
        Codec::Gzip,
        Codec::Lz4Hadoop,
        Codec::Lz4Raw,
        Codec::Zstd,
    ];
    let codec = codecs[usize::from(mode) % codecs.len()];
    if let Ok(out) = codec::decompress(codec, input, len) {
        assert_eq!(out.len(), len);
    }
    if codec == Codec::Zstd
        && let Ok(ours) = codec::zstd_up_to(input, LIMIT)
    {
        assert!(ours.len() <= LIMIT);
        let mut theirs = vec![0u8; ours.len()];
        if let Ok(n) = ruzstd::decoding::FrameDecoder::new().decode_all(input, &mut theirs) {
            assert_eq!(n, ours.len(), "ruzstd's length");
            assert!(theirs == ours, "ruzstd's bytes");
        }
    }
});
