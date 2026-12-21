# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""Writes tests/data/zstd/*.zst with the reference implementation's command
line tool (`zstd`): the inputs src/codec/zstd.rs's tests make again —
words, numbers as a Parquet page holds them, runs of zeros, bytes that do
not compress, and all of them one after the other — at levels from the
fastest to the strongest, with and without a checksum.

    python3 -I modules/files/tests/gen_zstd.py   # needs zstd on the PATH
"""

import os
import struct
import subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "data", "zstd")
WORDS = ["the", "database", "of", "a", "commit", "replica", "and", "page", "is", "to",
         "Zstandard", "with", "sequence", "literal", "in", "offset"]


def xorshift(x):
    """xorshift64's numbers after `x`."""
    while True:
        x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
        x ^= x >> 7
        x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
        yield x


def noise(n):
    """Bytes that do not compress."""
    out = bytearray()
    for x in xorshift(0x9E3779B97F4A7C15):
        if len(out) >= n:
            break
        out += struct.pack("<Q", x)
    return bytes(out[:n])


def words(n):
    """Text: words picked by xorshift64, twelve to a line."""
    out = bytearray()
    for k, x in enumerate(xorshift(0x2545F4914F6CDD1D), 1):
        if len(out) >= n:
            break
        out += WORDS[x % 16].encode() + (b"\n" if k % 12 == 0 else b" ")
    return bytes(out[:n])


def inputs():
    text = words(30000)
    numbers = b"".join(struct.pack("<qd", i, i * 0.5) for i in range(3000))
    zeros = bytes(200000)
    rand = noise(2000)
    return {
        "text": text,
        "numbers": numbers,
        "zeros": zeros,
        "noise": rand,
        # Over 128 KiB: more than one block.
        "mixed": text + text + rand + zeros[:5000] + numbers + text + text,
    }


def main():
    os.makedirs(OUT, exist_ok=True)
    for name, data in inputs().items():
        for args, tag in [(["-1"], "1"), (["-3", "--no-check"], "3"), (["-19"], "19")]:
            z = subprocess.run(["zstd", "-q", "-c", *args], input=data, capture_output=True, check=True).stdout
            with open(os.path.join(OUT, f"{name}-{tag}.zst"), "wb") as f:
                f.write(z)


if __name__ == "__main__":
    main()
