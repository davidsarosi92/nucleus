#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The time zone database nucleus carries (crates/sql/src/tz/tzdata.bin),
from a compiled IANA tz database — a zoneinfo directory of TZif files
(RFC 9636), `/usr/share/zoneinfo` by default:

    scripts/gen-tzdata.py [ZONEINFO]

Each zone's 64-bit transitions, its local time types and its POSIX TZ
string (for the times after its last transition); zones with the same
data share it (the database's links).  The format is nucleus's own,
read by crates/sql/src/tz/mod.rs (all integers little-endian):

    "NCTZ" 1  u8 len, the tz database's version
    u16 datasets; each: u8 types, each i32 offset (s), u8 dst, u8 len, abbreviation
                        u16 transitions: zigzag varint deltas (s), then a type byte each
                        u8 len, POSIX TZ string
    u16 names; each: u8 len, name, u16 dataset
"""

import hashlib
import os
import struct
import sys

OUT = os.path.join(os.path.dirname(__file__), "..", "crates", "sql", "src", "tz", "tzdata.bin")
SKIP = {"posixrules", "Factory", "localtime"}


def parse(b):
    """A TZif file's v2+ data: transitions, type indexes, types, footer."""
    if b[:4] != b"TZif" or b[4] < ord("2"):
        raise ValueError("not TZif version 2 or later")

    def header(o):
        return struct.unpack(">6l", b[o + 20 : o + 44])

    isut, isstd, leap, timecnt, typecnt, charcnt = header(0)
    o = 44 + timecnt * 5 + typecnt * 6 + charcnt + leap * 8 + isstd + isut
    isut, isstd, leap, timecnt, typecnt, charcnt = header(o)
    if leap:
        raise ValueError("leap seconds (a right/ zone)")
    o += 44
    times = struct.unpack(f">{timecnt}q", b[o : o + 8 * timecnt])
    o += 8 * timecnt
    index = b[o : o + timecnt]
    o += timecnt
    types = [struct.unpack(">lBB", b[o + 6 * i : o + 6 * i + 6]) for i in range(typecnt)]
    o += 6 * typecnt
    chars = b[o : o + charcnt]
    o += charcnt + isstd + isut
    footer = b[o:].strip(b"\n")
    abbr = [chars[a : chars.index(b"\0", a)] for (_, _, a) in types]
    return times, index, [(off, dst, abbr[i]) for i, (off, dst, _) in enumerate(types)], footer


def varint(n, out):
    z = ((n << 1) ^ (n >> 63)) & 0xFFFFFFFFFFFFFFFF
    while True:
        x = z & 0x7F
        z >>= 7
        if z:
            out.append(x | 0x80)
        else:
            out.append(x)
            return


def main():
    root = sys.argv[1] if len(sys.argv) > 1 else "/usr/share/zoneinfo"
    with open(os.path.join(root, "+VERSION")) as f:
        version = f.read().strip()
    names, datasets, by_hash = [], [], {}
    for d, dirs, files in os.walk(root):
        dirs[:] = sorted(x for x in dirs if x not in ("right", "posix"))
        for f in sorted(files):
            path = os.path.join(d, f)
            name = os.path.relpath(path, root)
            if name in SKIP:
                continue
            with open(path, "rb") as fh:
                b = fh.read()
            if b[:4] != b"TZif":
                continue
            data = parse(b)
            h = hashlib.sha256(repr(data).encode()).hexdigest()
            if h not in by_hash:
                by_hash[h] = len(datasets)
                datasets.append(data)
            names.append((name, by_hash[h]))
    out = bytearray(b"NCTZ\x01")
    out += bytes([len(version)]) + version.encode()
    out += struct.pack("<H", len(datasets))
    for times, index, types, footer in datasets:
        out.append(len(types))
        for off, dst, abbr in types:
            out += struct.pack("<iBB", off, dst, len(abbr)) + abbr
        out += struct.pack("<H", len(times))
        prev = 0
        for t in times:
            varint(t - prev, out)
            prev = t
        out += index
        out += bytes([len(footer)]) + footer
    out += struct.pack("<H", len(names))
    for name, i in sorted(names):
        out += bytes([len(name)]) + name.encode() + struct.pack("<H", i)
    with open(OUT, "wb") as f:
        f.write(out)
    print(f"tz database {version}: {len(names)} zones, {len(datasets)} datasets, {len(out)} bytes -> {OUT}")


if __name__ == "__main__":
    main()
