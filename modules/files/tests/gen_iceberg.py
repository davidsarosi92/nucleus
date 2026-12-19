# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""Writes tests/data/iceberg/: Apache Iceberg tables for the iceberg
connector's tests (PLAN.md §M24.5 Y6), by PyIceberg, then snapshots
written here that PyIceberg does not write — position deletes and
equality deletes (merge-on-read) — and the rows of every snapshot, read
by PyIceberg where it can (tests/data/iceberg/expected.txt).

The tables are written in a directory of their own and moved here, so
their metadata names a location that is gone: the tests read them with
`moved_paths 'true'`.

    python3 -m venv /tmp/ice && /tmp/ice/bin/pip install "pyiceberg[sql-sqlite,pyarrow]" fastavro
    /tmp/ice/bin/python -I modules/files/tests/gen_iceberg.py
"""

import copy
import datetime
import json
import os
import shutil
import tempfile
import uuid

import fastavro
import pyarrow as pa
import pyarrow.parquet as pq
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.expressions import EqualTo
from pyiceberg.table import StaticTable
from pyiceberg.types import LongType

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "iceberg")


def rows(start, n, remark=False, extra=False):
    regions = ["eu", "us", "ap", None]
    cols = {
        "id": pa.array(range(start, start + n), pa.int64()),
        "region": pa.array([regions[i % 4] for i in range(start, start + n)], pa.string()),
        "amount": pa.array([round(i * 1.25, 2) for i in range(start, start + n)], pa.float64()),
        "day": pa.array(
            [datetime.date(2026, 1, 1) + datetime.timedelta(days=i) for i in range(start, start + n)],
            pa.date32(),
        ),
        ("remark" if remark else "note"): pa.array(
            [None if i % 5 == 2 else f"n{i}" for i in range(start, start + n)], pa.string()
        ),
    }
    if extra:
        cols["extra"] = pa.array([i * 10 for i in range(start, start + n)], pa.int64())
    return pa.table(cols)


def newest_metadata(root):
    d = os.path.join(root, "metadata")
    return os.path.join(d, max(f for f in os.listdir(d) if f.endswith(".metadata.json")))


def avro_records(path):
    with open(path.removeprefix("file://"), "rb") as f:
        r = fastavro.reader(f)
        return r.writer_schema, dict(r.metadata), list(r)


def write_avro(path, schema, metadata, records):
    meta = {k: v for k, v in metadata.items() if not k.startswith("avro.")}
    with open(path, "wb") as f:
        fastavro.writer(f, fastavro.parse_schema(schema), records, codec="deflate", metadata=meta)


def merge_on_read(root, kind, delete_rows, partition, equality_ids=None):
    """A snapshot adding one delete file — `kind` 1 position deletes, 2
    equality deletes — of `partition` (a dict), its rows `delete_rows`
    (a pyarrow table)."""
    meta_path = newest_metadata(root)
    meta = json.load(open(meta_path))
    cur = meta["current-snapshot-id"]
    snap = next(s for s in meta["snapshots"] if s["snapshot-id"] == cur)
    seq = meta["last-sequence-number"] + 1
    sid = int(uuid.uuid4().int % (1 << 62))
    loc = meta["location"]
    # The delete file.
    name = f"delete-{kind}-{seq}.parquet"
    rel = "data/" + (f"region={partition['region']}/" if partition.get("region") else "") + name
    os.makedirs(os.path.dirname(os.path.join(root, rel)), exist_ok=True)
    pq.write_table(delete_rows, os.path.join(root, rel))
    size = os.path.getsize(os.path.join(root, rel))
    # A manifest for it: the schema of one of the table's data manifests.
    list_schema, list_meta, entries = avro_records(snap["manifest-list"])
    some = next(e for e in entries if e["content"] == 0)
    m_schema, m_meta, m_entries = avro_records(some["manifest_path"])
    template = m_entries[0]["data_file"]
    data_file = {k: None for k in template}
    data_file.update(
        content=kind,
        file_path=f"{loc}/{rel}",
        file_format="PARQUET",
        partition=partition,
        record_count=delete_rows.num_rows,
        file_size_in_bytes=size,
    )
    if "equality_ids" in data_file:
        data_file["equality_ids"] = equality_ids
    for k in ("column_sizes", "value_counts", "null_value_counts", "nan_value_counts",
              "lower_bounds", "upper_bounds", "split_offsets"):
        if k in data_file:
            data_file[k] = None
    entry = {"status": 1, "snapshot_id": sid, "sequence_number": None,
             "file_sequence_number": None, "data_file": data_file}
    m_meta = dict(m_meta, content="deletes")
    m_path = os.path.join(root, "metadata", f"deletes-{seq}-m0.avro")
    write_avro(m_path, m_schema, m_meta, [entry])
    # The manifest list: the parent's, and the new manifest.
    new = dict(some)
    new.update(
        manifest_path=f"{loc}/metadata/deletes-{seq}-m0.avro",
        manifest_length=os.path.getsize(m_path),
        content=1,
        sequence_number=seq,
        min_sequence_number=seq,
        added_snapshot_id=sid,
        added_files_count=1,
        existing_files_count=0,
        deleted_files_count=0,
        added_rows_count=delete_rows.num_rows,
        existing_rows_count=0,
        deleted_rows_count=0,
        partitions=[{"contains_null": False, "contains_nan": False,
                     "lower_bound": partition["region"].encode(),
                     "upper_bound": partition["region"].encode()}],
    )
    l_meta = dict(list_meta, **{"snapshot-id": str(sid), "parent-snapshot-id": str(cur),
                                "sequence-number": str(seq)})
    l_path = os.path.join(root, "metadata", f"snap-{sid}-deletes.avro")
    write_avro(l_path, list_schema, l_meta, entries + [new])
    # The metadata.
    now = meta["last-updated-ms"] + 1000
    meta = copy.deepcopy(meta)
    meta["snapshots"].append({
        "snapshot-id": sid, "parent-snapshot-id": cur, "sequence-number": seq,
        "timestamp-ms": now, "manifest-list": f"{loc}/metadata/snap-{sid}-deletes.avro",
        "summary": {"operation": "delete"}, "schema-id": snap.get("schema-id", meta["current-schema-id"]),
    })
    meta["current-snapshot-id"] = sid
    meta["last-sequence-number"] = seq
    meta["last-updated-ms"] = now
    meta["snapshot-log"].append({"snapshot-id": sid, "timestamp-ms": now})
    meta.setdefault("refs", {})["main"] = {"snapshot-id": sid, "type": "branch"}
    n = int(os.path.basename(meta_path).split("-")[0]) + 1
    with open(os.path.join(root, "metadata", f"{n:05d}-{uuid.uuid4()}.metadata.json"), "w") as f:
        json.dump(meta, f, indent=1)
    return sid


def sales(work):
    """Format version 2, partitioned by region: appends, a delete
    rewriting files, a renamed and an added column, then position and
    equality deletes."""
    cat = SqlCatalog("t", uri=f"sqlite:///{work}/cat.db", warehouse=f"file://{work}")
    cat.create_namespace("db")
    t = cat.create_table("db.sales", schema=rows(0, 1).schema, properties={"format-version": "2"})
    with t.update_spec() as u:
        u.add_identity("region")
    t.append(rows(0, 40))
    t.append(rows(40, 20))
    t.delete(EqualTo("id", 10))
    with t.update_schema() as u:
        u.rename_column("note", "remark")
        u.add_column("extra", LongType())
    t = cat.load_table("db.sales")
    t.append(rows(60, 12, remark=True, extra=True))
    root = os.path.join(work, "db", "sales")
    # Position deletes: rows 0 and 2 of the eu partition's first file.
    t = cat.load_table("db.sales")
    eu = sorted(
        f.file.file_path for f in t.scan().plan_files() if f.file.partition[0] == "eu"
    )[0]
    merge_on_read(root, 1, pa.table({"file_path": [eu, eu], "pos": pa.array([0, 2], pa.int64())}),
                  {"region": "eu"})
    # Equality deletes on id in the us partition: 1, 5 and 61 (older
    # data), 999 (none).
    ids = pa.table({"id": pa.array([1, 5, 61, 999], pa.int64())})
    merge_on_read(root, 2, ids, {"region": "us"}, equality_ids=[1])
    return root


def main():
    if os.path.exists(OUT):
        shutil.rmtree(OUT)
    os.makedirs(OUT)
    work = tempfile.mkdtemp(prefix="nucleus-iceberg-")
    root = sales(work)
    meta = json.load(open(newest_metadata(root)))
    lines = []
    prev = None
    for s in meta["snapshots"]:
        sid = s["snapshot-id"]
        st = StaticTable.from_metadata(newest_metadata(root))
        try:
            t = st.scan(snapshot_id=sid).to_arrow()
            ids = sorted(t.column("id").to_pylist())
            amount = round(sum(t.column("amount").to_pylist()), 2)
            by = "pyiceberg"
        except Exception as e:  # equality deletes: PyIceberg reads none
            assert "quality" in str(e), e
            # The previous snapshot's rows less the deleted ids of the us
            # partition (ids 1 mod 4).
            ids = [i for i in prev[0] if not (i in (1, 5, 61, 999) and i % 4 == 1)]
            amount = round(sum(round(i * 1.25, 2) for i in ids), 2)
            by = "here"
        prev = (ids, amount)
        lines.append(f"sales {sid} {amount} {by} {','.join(map(str, ids))}")
    shutil.copytree(root, os.path.join(OUT, "sales"))
    shutil.rmtree(work)
    with open(os.path.join(OUT, "expected.txt"), "w") as f:
        # A line a snapshot, in order: the table, the snapshot, sum(amount),
        # who read it, the ids.
        f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
