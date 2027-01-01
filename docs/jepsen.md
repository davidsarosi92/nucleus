<!--
SPDX-FileCopyrightText: 2026 Dávid Sárosi
SPDX-License-Identifier: AGPL-3.0-only
-->

# A brief for a Jepsen analysis of nucleus's distributed layer

PLAN.md §M23.5.  What an outside analysis — Jepsen's own, on a real
network — would be asked to test: what nucleus claims, how to run it,
what it has been tested with so far, and what is known to be weak.  The
analysis itself is commissioned by the project's owner; this page is
what it starts from, kept current with the code.

## What is claimed

nucleus's distributed layer (DOCS.md §6.7) keeps a cluster's data in
*ranges*, each a Raft group of (by default) three voters; a *driver*
(the system range's leader) places replicas, moves them and
leaderships, splits and merges ranges, and hands out timestamps.

| surface | how a client reaches it | claimed |
|---|---|---|
| the replicated key-value store | `nucleus cluster kv get/put/delete/cas`, through any server | **linearizable**, key by key: writes through a range's Raft log; reads by ReadIndex or a leader's lease (CheckQuorum; no lease read during a leadership transfer) |
| SQL on the ranges | `nucleus server … --cluster-sql host:port`; the nucleus protocol (drivers for Rust, C, C++, Python, JS/TS, Java, Go, .NET, Swift, Dart) | transactions across ranges are **strictly serializable** with the oracle's timestamps (`cluster init --timestamps oracle`, the default), **serializable** with hybrid logical clocks (`--timestamps hlc[:ms]`, a bound on clock offset, 500 ms by default); an acknowledged commit survives any minority of each range's voters failing |
| replication of one database (§M17.5) | `nucleus server --replication`, `--cluster …` with a witness with `--sync-replicas k`, a commit is answered and visible only once k replicas applied it durably, so nothing a client read is missing from a replica promoted later; failover by leases and epochs (`--cluster`, a witness): a replica takes no commit of a replaced primary |

What it does not claim: snapshot reads at a past timestamp on the
cluster (`AS OF` is not served there); bounded staleness; anything for
clocks past the bound with hybrid clocks (a node whose frames are
stamped further ahead than the bound is refused, and stops itself past
80 % of it — CockroachDB's rule).

An operation whose answer was lost is unknown: SQLSTATE `40001` and the
cluster's "not committed" mean it did not commit; `40003` and a broken
connection mean it may have.

## Running a cluster

```sh
nucleus cluster init n1 --address 10.0.0.1:26100 --locality zone=a [--timestamps hlc]
nucleus server n1 --listen 10.0.0.1:26100 --cluster-sql 10.0.0.1:26200
nucleus server n2 --listen 10.0.0.2:26100 --locality zone=b \
    --join 10.0.0.1:26100 --cluster-sql 10.0.0.2:26200
# … as many as wanted; --advertise when the address others reach differs
nucleus cluster nodes -h 10.0.0.1:26200         # nc_catalog.nodes
```

Each server also takes `--tls-cert`, `--tls-key` and `--peer-tls-ca`
(DOCS.md §9): nodes do not speak in the clear across machines.  For a test
on a network of its own `--insecure` lets them.

Every node keeps its directory (`<dir>/cluster-node`: the ranges' store
and their Raft log) and its peers' addresses, so it can be killed and
started again with the same command.  `--node-dead-after <s>` (300 by
default) is how long a node may be unheard before its replicas are made
again elsewhere; `nucleus cluster decommission <node>` moves them off
first.

## Tested so far

- **The simulator** (`crates/raft/tests/sim.rs`; FoundationDB's way:
  every node a state machine, every event at a simulated time): message
  loss, delay and reordering, partitions, crashes and restarts with torn
  writes, failing and slow disks, clocks drifting and offset, voters
  replaced, ranges split, merged and moved, leaderships transferred.
  10,000 seeds per change: 3.7 M commands, 330,000 elections, 409,000
  faults, 161,000 crashes, 2 M client operations linearizable, 1.7 M
  timestamps in order; transactions' histories checked by a replay and
  by Elle (`scripts/sim-elle.sh`).
- **Elle on one node** (CI's `elle` job, §M14.29 S5): list-append at
  every isolation level.
- **Real processes** (`editions/nucleus/tests/jepsen.rs`, §M23 B5): five
  servers, each node's way in through a proxy, a nemesis of kills,
  pauses, one-way cuts and slow links; the bank, Elle's list-append and
  registers (Knossos's `cas-register`); with the oracle's timestamps
  and with hybrid clocks (until 0.5.7 with the oracle's alone, which hid
  gh #90).  A minute of each in CI; 20 minutes
  locally found no anomaly.  The checks' power: a mutant that skips the
  refresh of a transaction's reads is found by every one.

Not tested yet, where Jepsen's analysis adds most: a real network
between machines (partitions that are not a proxy's, `iptables`-style,
asymmetric and flapping); real clock skew and jumps between machines
(hybrid clocks near and past their bound); disks that lie (lost
`fsync`, torn pages under power loss — the simulator's model only);
membership changes during partitions on real processes; long runs on
many nodes.

## Known weaknesses

- A fault of a node stalls clients on hot keys for 2–5 s: its
  transactions' intents hold until their records are taken for
  abandoned (2 s), a kill's longer (gh #41).
- A restart replays up to 64 MiB of the range store's log; recovery's
  memory and the old versions it writes again (gh #40).
- Every read goes through a range's Raft log and is applied on every
  replica (gh #37); a round costs two syncs a side (gh #35).

## Suggested workloads

Jepsen's `bank`, `append` (Elle), `rw-register` and `register` (with
`cas`), `set`, and a `monotonic` sequence; on both timestamp sources;
with the nemeses `partition` (majorities, rings, bridges), `kill`,
`pause`, `clock` (bumps, strobes) and membership changes (`decommission`,
joins) — the last against the driver's node in particular, as it runs
the placement and the oracle.
