# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""Writes tests/data/generated/*.parquet with pyarrow: the types, encodings,
codecs, page indexes and Bloom filters parquet-testing's files leave out.
Then run tests/gen_expected.py for their expected values.

    python3 -I modules/files/tests/gen_fixtures.py   # needs pyarrow
"""

import datetime
import decimal
import os
import random
import uuid

import pyarrow as pa
import pyarrow.parquet as pq

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "generated")
N = 60


def table():
    rnd = random.Random(7)

    def maybe(v, i, every=7):
        return None if i % every == 3 else v

    D = decimal.Decimal
    rows = range(N)
    cols = {
        "b": pa.array([maybe(i % 3 == 0, i) for i in rows], pa.bool_()),
        "i8": pa.array([maybe((i * 37) % 256 - 128, i) for i in rows], pa.int8()),
        "i16": pa.array([(i * 997) % 65536 - 32768 for i in rows], pa.int16()),
        "i32": pa.array([maybe(rnd.randint(-2**31, 2**31 - 1), i) for i in rows], pa.int32()),
        "i64": pa.array([rnd.randint(-2**63, 2**63 - 1) for i in rows], pa.int64()),
        "u8": pa.array([(i * 7) % 256 for i in rows], pa.uint8()),
        "u16": pa.array([(i * 1999) % 65536 for i in rows], pa.uint16()),
        "u32": pa.array([maybe(rnd.randint(0, 2**32 - 1), i) for i in rows], pa.uint32()),
        "u64": pa.array([rnd.randint(0, 2**64 - 1) for i in rows], pa.uint64()),
        "f16": pa.array([maybe(float(i) / 4 - 3, i) for i in rows], pa.float16()),
        "f32": pa.array([maybe(rnd.uniform(-1e6, 1e6), i) for i in rows], pa.float32()),
        "f64": pa.array([[float("nan"), -0.0, float("inf")][i] if i < 3 else rnd.uniform(-1e9, 1e9) for i in rows], pa.float64()),
        "s": pa.array([maybe(["", "é", "naïve 🦀", "x" * 40][i % 4] + str(i), i) for i in rows], pa.string()),
        "bin": pa.array([bytes([i, 0, 255 - i]) * (i % 3) for i in rows], pa.binary()),
        "fsb": pa.array([bytes([i, i + 1, i + 2]) for i in rows], pa.binary(3)),
        "d": pa.array([maybe(datetime.date(1900, 1, 1) + datetime.timedelta(days=i * 3001), i) for i in rows], pa.date32()),
        "t_ms": pa.array([maybe(datetime.time(i % 24, i % 60, i % 60, (i * 1000) % 1000000), i) for i in rows], pa.time32("ms")),
        "t_us": pa.array([datetime.time(i % 24, (i * 7) % 60, 0, i * 13) for i in rows], pa.time64("us")),
        "t_ns": pa.array([maybe(i * 1_234_567_891, i) for i in rows], pa.time64("ns")),
        "ts_ms": pa.array([maybe(i * 86_400_000 * 97 - 2_000_000_000_000, i) for i in rows], pa.timestamp("ms", tz="UTC")),
        "ts_us": pa.array([i * 3_600_000_123 for i in rows], pa.timestamp("us")),
        "ts_ns": pa.array([maybe(i * 1_000_000_007_001 - 5, i) for i in rows], pa.timestamp("ns", tz="Europe/Budapest")),
        "dec9": pa.array([maybe(D(i * 12345 - 300000).scaleb(-2), i) for i in rows], pa.decimal128(9, 2)),
        "dec18": pa.array([D(rnd.randint(-10**17, 10**17)).scaleb(-4) for i in rows], pa.decimal128(18, 4)),
        "dec38": pa.array([maybe(D(rnd.randint(-10**37, 10**37)).scaleb(-10), i) for i in rows], pa.decimal128(38, 10)),
        "dec50": pa.array([D(rnd.randint(-10**49, 10**49)).scaleb(-5) for i in rows], pa.decimal256(50, 5)),
        "uuid": pa.array([maybe(uuid.UUID(int=rnd.getrandbits(128)).bytes, i) for i in rows], pa.uuid()),
        "js": pa.array([maybe('{"k":%d}' % i, i) for i in rows], pa.json_()),
        "dict": pa.array([["red", "green", "blue"][i % 3] for i in rows]).dictionary_encode(),
        "l_i": pa.array([maybe([None if j == 2 else j * i for j in range(i % 5)], i) for i in rows], pa.list_(pa.int32())),
        "l_s": pa.array([maybe([str(j) * (j + 1) for j in range(i % 4)], i, 5) for i in rows], pa.list_(pa.string())),
        "ll": pa.array([[[i, j] for j in range(i % 3)] for i in rows], pa.list_(pa.list_(pa.int64()))),
        "st": pa.array([maybe({"a": i, "b": [str(i)] * (i % 3), "c": {"x": None if i % 2 else 1.5}}, i) for i in rows],
                       pa.struct([("a", pa.int32()), ("b", pa.list_(pa.string())), ("c", pa.struct([("x", pa.float64())]))])),
        "m": pa.array([maybe([("k%d" % j, j if j % 2 else None) for j in range(i % 4)], i) for i in rows], pa.map_(pa.string(), pa.int32())),
    }
    return pa.table(cols)


def main():
    os.makedirs(OUT, exist_ok=True)
    t = table()
    common = dict(row_group_size=40, store_decimal_as_integer=True)
    pq.write_table(t, os.path.join(OUT, "types_v1_snappy.parquet"), compression="snappy", data_page_version="1.0", **common)
    flat = [c for c in t.column_names if c not in ("l_i", "l_s", "ll", "st", "m", "dict", "b", "f16", "fsb", "uuid", "dec50")]
    enc = {}
    for c in flat:
        ty = t.schema.field(c).type
        if pa.types.is_floating(ty) or c in ("i64",):
            enc[c] = "BYTE_STREAM_SPLIT"
        elif pa.types.is_integer(ty) or pa.types.is_temporal(ty) or pa.types.is_decimal(ty) and ty.precision <= 18:
            enc[c] = "DELTA_BINARY_PACKED"
        elif c in ("s",):
            enc[c] = "DELTA_LENGTH_BYTE_ARRAY"
        elif c in ("bin", "js", "dec38"):
            enc[c] = "DELTA_BYTE_ARRAY"
    for c in list(enc):
        if c in ("i64",):
            enc[c] = "DELTA_BINARY_PACKED"
    pq.write_table(t, os.path.join(OUT, "types_v2_zstd_delta.parquet"), compression="zstd", data_page_version="2.0",
                   use_dictionary=False, column_encoding=enc, **common)
    pq.write_table(t, os.path.join(OUT, "types_v2_gzip_split.parquet"), compression="gzip", data_page_version="2.0",
                   use_dictionary=False, use_byte_stream_split=["f16", "f32", "f64", "i32", "u64", "fsb", "dec18", "dec50", "uuid"],
                   **common)
    pq.write_table(t, os.path.join(OUT, "types_lz4_pages.parquet"), compression="lz4", data_page_version="1.0",
                   max_rows_per_page=7, write_page_index=True, **common)
    pq.write_table(t, os.path.join(OUT, "types_v2_pages.parquet"), compression="none", data_page_version="2.0",
                   max_rows_per_page=5, write_page_index=True, use_dictionary=["dict", "s"], **common)
    bloom = {c: {"ndv": N, "fpp": 0.01} for c in ("i32", "i64", "u32", "f32", "f64", "s", "bin", "fsb", "d", "t_ms", "t_us",
                                                   "t_ns", "ts_ms", "ts_us", "ts_ns", "dec9", "dec18", "dec38", "uuid", "u64", "i8")}
    pq.write_table(t, os.path.join(OUT, "bloom.parquet"), bloom_filter_options=bloom, **common)
    for f in sorted(os.listdir(OUT)):
        print(f, os.path.getsize(os.path.join(OUT, f)))


if __name__ == "__main__":
    main()
