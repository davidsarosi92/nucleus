#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""TPC-H on a cluster against one server (PLAN.md §M22 Q4): writes the
generated data (bench/tpch_data.py), the schema, the indexes and the 22
queries (bench/tpch_queries.py) into a directory for
`crates/server/tests/dist_query_bench.rs`'s `tpch_on_the_cluster`:

    bench/tpch_cluster.py --sf 0.01 --out target/tpch-cluster
    NUCLEUS_TPCH_DIR=target/tpch-cluster cargo test --release \\
        -p nucleus-server --test dist_query_bench tpch -- --ignored --nocapture
"""
import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from tpch import INDEXES  # noqa: E402
from tpch_data import SCHEMA, TABLES, generate  # noqa: E402
from tpch_queries import QUERIES  # noqa: E402


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--sf", type=float, default=0.01)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    generate(a.sf, a.out)
    ddl = [s.strip().replace("{with_}", "") for s in SCHEMA.split(";") if s.strip()]
    with open(os.path.join(a.out, "schema.sql"), "w") as f:
        f.write(";\n".join(ddl + INDEXES) + "\n")
    with open(os.path.join(a.out, "tables.txt"), "w") as f:
        f.write("\n".join(TABLES) + "\n")
    for n, sql in QUERIES.items():
        with open(os.path.join(a.out, f"q{n}.sql"), "w") as f:
            f.write(sql.strip().rstrip(";") + "\n")
    print(a.out)


if __name__ == "__main__":
    main()
