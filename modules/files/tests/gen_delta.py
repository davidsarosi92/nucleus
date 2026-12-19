# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""Writes tests/data/delta/: Delta Lake tables for the delta connector's
tests (PLAN.md §M24.5 Y5), by delta-rs (the `deltalake` package), then
commits written here that delta-rs does not write — deletion vectors,
inline and in a file — and the rows of every version as delta-rs reads
them, for the tests to compare with (tests/data/delta/expected.txt).

    python3 -m venv /tmp/dl && /tmp/dl/bin/pip install deltalake pyarrow
    /tmp/dl/bin/python -I modules/files/tests/gen_delta.py
"""

import datetime
import json
import os
import shutil
import struct
import uuid
import zlib

import pyarrow as pa
import pyarrow.parquet as pq
from deltalake import DeltaTable, write_deltalake

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "delta")
Z85 = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#"


def z85(b):
    assert len(b) % 4 == 0
    out = []
    for i in range(0, len(b), 4):
        n = struct.unpack(">I", b[i:i + 4])[0]
        chars = []
        for _ in range(5):
            chars.append(Z85[n % 85])
            n //= 85
        out.append("".join(reversed(chars)))
    return "".join(out)


def bitmap(positions):
    """The Delta deletion vector form: its magic, then a 64-bit roaring
    bitmap in the portable format (array containers only)."""
    by_hi = {}
    for p in sorted(set(positions)):
        by_hi.setdefault(p >> 32, []).append(p & 0xFFFFFFFF)
    out = struct.pack("<I", 1681511377) + struct.pack("<Q", len(by_hi))
    for hi, lows in sorted(by_hi.items()):
        out += struct.pack("<I", hi)
        conts = {}
        for v in lows:
            conts.setdefault(v >> 16, []).append(v & 0xFFFF)
        assert all(len(c) <= 4096 for c in conts.values())
        body = struct.pack("<II", 12346, len(conts))
        for k, vs in sorted(conts.items()):
            body += struct.pack("<HH", k, len(vs) - 1)
        offset = 8 + 8 * len(conts)
        for k, vs in sorted(conts.items()):
            body += struct.pack("<I", offset)
            offset += 2 * len(vs)
        for k, vs in sorted(conts.items()):
            body += b"".join(struct.pack("<H", v) for v in vs)
        out += body
    return out


def rows(start, n):
    regions = ["eu", "us", "ap", None]
    return pa.table(
        {
            "id": pa.array(range(start, start + n), pa.int64()),
            "region": pa.array([regions[i % 4] for i in range(start, start + n)], pa.string()),
            "amount": pa.array([round(i * 1.25, 2) for i in range(start, start + n)], pa.float64()),
            "day": pa.array(
                [datetime.date(2026, 1, 1) + datetime.timedelta(days=i) for i in range(start, start + n)],
                pa.date32(),
            ),
            "note": pa.array([None if i % 5 == 2 else f"n{i}" for i in range(start, start + n)], pa.string()),
        }
    )


def log(root, version, actions):
    path = os.path.join(root, "_delta_log", f"{version:020d}.json")
    assert not os.path.exists(path)
    with open(path, "w") as f:
        for a in actions:
            f.write(json.dumps(a, separators=(",", ":")) + "\n")


def live_adds(root, version):
    """The add actions live at `version` (as delta-rs's log replay has
    them): their paths and the actions themselves."""
    dt = DeltaTable(root, version=version)
    want = {os.path.basename(u) for u in dt.file_uris()}
    adds = {}
    for name in sorted(os.listdir(os.path.join(root, "_delta_log"))):
        if not name.endswith(".json"):
            continue
        with open(os.path.join(root, "_delta_log", name)) as f:
            for line in f:
                a = json.loads(line)
                if "add" in a:
                    adds[a["add"]["path"]] = a["add"]
                if "remove" in a:
                    adds.pop(a["remove"]["path"], None)
    return [adds[p] for p in sorted(adds) if os.path.basename(p) in want]


def sales():
    """Partitioned by region; versions 0–3 by delta-rs (a delete
    rewriting files, a checkpoint at 2), 4 a deletion vector inline, 5
    one in a file."""
    root = os.path.join(OUT, "sales")
    write_deltalake(root, rows(0, 40), partition_by=["region"])  # v0
    write_deltalake(root, rows(40, 20), partition_by=["region"], mode="append")  # v1
    DeltaTable(root).delete("id % 10 = 0")  # v2
    DeltaTable(root).create_checkpoint()
    write_deltalake(root, rows(60, 12), partition_by=["region"], mode="append")  # v3
    now = 1_766_000_000_000
    protocol = {
        "protocol": {
            "minReaderVersion": 3,
            "minWriterVersion": 7,
            "readerFeatures": ["deletionVectors"],
            "writerFeatures": ["deletionVectors"],
        }
    }
    meta = DeltaTable(root).metadata()
    metadata = {
        "metaData": {
            "id": meta.id,
            "format": {"provider": "parquet", "options": {}},
            "schemaString": DeltaTable(root).schema().to_json(),
            "partitionColumns": meta.partition_columns,
            "configuration": {"delta.enableDeletionVectors": "true"},
            "createdTime": now,
        }
    }
    # v4: an inline deletion vector on the eu files' first.
    adds = live_adds(root, 3)
    eu = [a for a in adds if a["partitionValues"].get("region") == "eu"][0]
    data = bitmap([0, 2, 5])
    padded = data + b"\0" * (-len(data) % 4)
    dv = {"storageType": "i", "pathOrInlineDv": z85(padded), "sizeInBytes": len(data), "cardinality": 3}
    log(root, 4, [
        {"commitInfo": {"timestamp": now, "operation": "DELETE"}},
        protocol,
        metadata,
        {"remove": {"path": eu["path"], "deletionTimestamp": now, "dataChange": True,
                    "partitionValues": eu["partitionValues"], "size": eu["size"]}},
        {"add": dict(eu, deletionVector=dv, modificationTime=now)},
    ])
    # v5: a deletion vector in a file of its own (under a prefix) on the
    # us files' first — the rows 1 and 3, then the last.
    us = [a for a in adds if a["partitionValues"].get("region") == "us"][0]
    n = pq.ParquetFile(os.path.join(root, us["path"])).metadata.num_rows
    data = bitmap([1, 3, n - 1])
    u = uuid.UUID("0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0")
    os.makedirs(os.path.join(root, "ab"), exist_ok=True)
    with open(os.path.join(root, "ab", f"deletion_vector_{u}.bin"), "wb") as f:
        f.write(b"\x01")
        f.write(struct.pack(">I", len(data)) + data + struct.pack(">I", zlib.crc32(data)))
    dv = {"storageType": "u", "pathOrInlineDv": "ab" + z85(u.bytes), "offset": 1,
          "sizeInBytes": len(data), "cardinality": 3}
    log(root, 5, [
        {"commitInfo": {"timestamp": now + 1, "operation": "DELETE"}},
        {"remove": {"path": us["path"], "deletionTimestamp": now + 1, "dataChange": True,
                    "partitionValues": us["partitionValues"], "size": us["size"]}},
        {"add": dict(us, deletionVector=dv, modificationTime=now + 1)},
    ])
    return root, 6


def plain():
    """Not partitioned, several files, statistics for pruning."""
    root = os.path.join(OUT, "plain")
    for i in range(4):
        write_deltalake(root, rows(i * 100, 100), mode="append" if i else "error")
    return root, 4


def main():
    if os.path.exists(OUT):
        shutil.rmtree(OUT)
    os.makedirs(OUT)
    lines = []
    for make in (sales, plain):
        root, versions = make()
        name = os.path.basename(root)
        for v in range(versions):
            t = DeltaTable(root, version=v).to_pyarrow_table(engine="datafusion")
            ids = sorted(t.column("id").to_pylist())
            amount = round(sum(t.column("amount").to_pylist()), 2)
            lines.append(f"{name} {v} {amount} {','.join(map(str, ids))}")
    # A line a version: the table, the version, sum(amount), the ids.
    with open(os.path.join(OUT, "expected.txt"), "w") as f:
        f.write("\n".join(lines) + "\n")

if __name__ == "__main__":
    main()
