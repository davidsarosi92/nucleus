# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""Writes tests/data/expected/<dir>/<file>.tsv: what pyarrow (the
reference reader) reads from each Parquet file of tests/data/parquet-testing
and tests/data/generated, in
the canonical form the conformance test (tests/parquet.rs) renders
nucleus's values in.  Columns pyarrow gives nested other than a list of
primitives are SKIP (the reader renders them as JSON; the test checks
those by hand).

    python3 -I modules/files/tests/gen_expected.py   # needs pyarrow
"""

import datetime
import decimal
import os
import struct
import sys
import uuid

import pyarrow as pa
import pyarrow.parquet as pq

HERE = os.path.dirname(os.path.abspath(__file__))
DIRS = ["parquet-testing", "generated"]
EPOCH_2000_US = 946684800 * 1_000_000
DAY_2000 = datetime.date(2000, 1, 1)
# Files pyarrow cannot read, or reads wrongly (INT96 past 64-bit
# nanoseconds): the test checks them by hand.
SKIP = {
    "flba12_timestamp.parquet",
    "incorrect_map_schema.parquet",
    "int96_from_spark.parquet",
    "large_string_map.brotli.parquet",
}


def scalar(t):
    t = getattr(t, "storage_type", t) if isinstance(t, pa.BaseExtensionType) else t
    return not (pa.types.is_list(t) or pa.types.is_large_list(t) or pa.types.is_struct(t) or pa.types.is_map(t))


def canon(t, v):
    if v is None:
        return "N"
    if isinstance(t, pa.BaseExtensionType):
        if t.extension_name == "arrow.uuid":
            return "s" + str(v if isinstance(v, uuid.UUID) else uuid.UUID(bytes=bytes(v))).encode().hex()
        if t.extension_name == "arrow.json":
            return "s" + v.encode().hex()
        t = t.storage_type
    if pa.types.is_boolean(t):
        return "t" if v else "f"
    if pa.types.is_uint64(t):
        return "n" + str(v)
    if pa.types.is_integer(t):
        return str(v)
    if pa.types.is_float16(t) or pa.types.is_float32(t):
        return "r" + struct.pack(">f", v).hex()
    if pa.types.is_float64(t):
        return "d" + struct.pack(">d", v).hex()
    if pa.types.is_string(t) or pa.types.is_large_string(t):
        return "s" + v.encode().hex()
    if pa.types.is_binary(t) or pa.types.is_large_binary(t) or pa.types.is_fixed_size_binary(t):
        return "b" + bytes(v).hex()
    if pa.types.is_decimal(t):
        if t.precision > 38:
            return "s" + format(v, "f").encode().hex()
        return "n" + format(v, "f")
    if pa.types.is_date(t):
        return "D" + str((v - DAY_2000).days)
    if pa.types.is_null(t):
        return "N"
    raise TypeError(f"no canonical form for {t}")


def raw_canon(t, arr):
    """Times and timestamps from their integers (no Python datetime
    rounding): microseconds, floored."""
    unit = {"s": 1_000_000, "ms": 1000, "us": 1, "ns": None}[t.unit]
    ints = arr.view(pa.int32() if pa.types.is_time32(t) else pa.int64()).to_pylist()
    out = []
    for i in ints:
        if i is None:
            out.append("N")
            continue
        us = i // 1000 if unit is None else i * unit
        if pa.types.is_timestamp(t):
            out.append(("Z" if t.tz else "P") + str(us - EPOCH_2000_US))
        else:
            out.append("T" + str(us))
    return out


def column(arr):
    arr = arr.combine_chunks() if isinstance(arr, pa.ChunkedArray) else arr
    if pa.types.is_dictionary(arr.type):
        arr = arr.dictionary_decode()
    t = arr.type
    if pa.types.is_timestamp(t) or pa.types.is_time(t):
        return raw_canon(t, arr)
    if pa.types.is_list(t) or pa.types.is_large_list(t):
        et = t.value_type
        if not scalar(et) or pa.types.is_null(et):
            return ["SKIP"] * len(arr)
        out = []
        for i in range(len(arr)):
            if not arr[i].is_valid:
                out.append("N")
                continue
            vals = arr[i].values
            items = column(vals)
            out.append("[" + ",".join(items) + "]")
        return out
    if not scalar(t):
        return ["SKIP"] * len(arr)
    return [canon(t, v) for v in arr.to_pylist()]


def main():
    for d in DIRS:
        src = os.path.join(HERE, "data", d)
        out = os.path.join(HERE, "data", "expected", d)
        os.makedirs(out, exist_ok=True)
        for name in sorted(os.listdir(src)):
            if not name.endswith(".parquet") or name in SKIP:
                continue
            f = pq.ParquetFile(os.path.join(src, name))
            lines = []
            for g in range(f.metadata.num_row_groups):
                t = f.read_row_group(g)
                cols = [column(t.column(i)) for i in range(t.num_columns)]
                if g == 0:
                    lines.append("\t".join(c.replace("\t", " ") for c in t.column_names))
                lines.append(f"# row group {g}: {t.num_rows}")
                for r in range(t.num_rows):
                    lines.append("\t".join(c[r] for c in cols))
            with open(os.path.join(out, name[: -len(".parquet")] + ".tsv"), "w") as o:
                o.write("\n".join(lines) + "\n")
            print(d, name, f.metadata.num_rows)


if __name__ == "__main__":
    sys.exit(main())
