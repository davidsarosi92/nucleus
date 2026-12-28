# Benchmarks

nucleus against PostgreSQL on the same machine and data (PLAN.md §M14.11
L8).  The suite is `bench/run.py`: one workload — a 4-column table loaded
by `INSERT … SELECT`, counts, a filtered scan, a sum, a 1000-group
`GROUP BY`, a sort, a self-join, 1000 reads by key, an update of a quarter
of the rows and a delete of a tenth — run statement by statement through
each system's own client with `\timing`, both as client and server:
nucleus as `nucleus server` driven by `nucleus sql -h` over its own
protocol, `ncp`; PostgreSQL, the baseline, through `psql`.  nucleus's
PostgreSQL protocol (`--pg-compat`) is not used.

Every number goes through one method (PLAN.md §M14.31 P1,
`bench/method.py`): the systems run in turn on the same machine, each
read cold (its server just restarted) and warm, five rounds or more
(three for a step whose round takes over ten minutes); a number is the
median of its rounds with a 95 % interval and the spread (`±` the
coefficient of variation), a measurement spreading past 10 % is run
again (unless its rounds took over ten minutes) and still past it
marked ⚠; a ratio is claimed only where
the two intervals do not overlap and the medians are more than 10 %
apart (`≈` otherwise: a number moves by that much between sessions on
one machine — Kalibera and Jones, 2013); a round starts only when the
machine's other work is under 2.5 cores (what it waited is kept in the
results); a second run reproduces a number when it is not apart from
the first by the same test, and on TPC-H and ClickBench each system's
plan of each query is kept beside its times, so a time that moved shows
whether its plan moved with it; every answer is checked against the
other system's.  PostgreSQL runs natively in a
cluster of its own, tuned for the machine (`bench/pg.py`), what it runs
with recorded beside the results.

CI runs the suite on every push to `main` with a million rows against the
`postgres:18` image (job **benchmarks against PostgreSQL**; the table is
in the job summary, the numbers in the `bench` artifact).  It fails only
when a run fails or an answer differs: shared runners are too noisy for
thresholds.

## Reproduce

Every number below comes from `bench/all.sh`: each step writes
`bench/results/<step>.json` — every round's numbers, their medians and
intervals, the environment (machine, load, systems, commit), the
command — and each table here is that file through `method.py show`;
the line under a table is the environment it was measured in.

```sh
brew install postgresql@18 pgvector   # the native baseline (bench/pg.py's cluster)
bash bench/all.sh                     # build, then every step (about a day)
bash bench/all.sh list                # the steps
bash bench/all.sh build tpch knn      # some of them
python3 bench/method.py show bench/results/tpch.json        # a results file as a table
RESULTS=bench/results-2 bash bench/all.sh                   # a second run elsewhere …
python3 bench/method.py reproduce bench/results/tpch.json bench/results-2/tpch.json  # … reproduces?
```

The data a step needs (TPC-H's generator, ClickBench's hits, SIFT,
BEIR, MS MARCO, LongMemEval) is fetched by the command its error
names; ParadeDB runs in Docker (the container `nucleus-paradedb`,
started and stopped by the script).  A single suite run, without the
method's rounds:

```sh
python3 bench/run.py --nucleus target/release/nucleus --rows 1000000 --out /tmp/run.json
python3 bench/run.py --nucleus target/release/nucleus --no-pg   # nucleus alone
```

## Local runs

Every step of `bench/all.sh` writes `bench/results/<step>.json` — each
round's numbers, the environment, the command — and every table below is
`python3 bench/method.py show bench/results/<step>.json`: a median, its
95 % interval in brackets, `±` the spread, ⚠ where it stayed past 10 %,
`≈` where two intervals overlap.  The machine: an Apple M2 Pro (6
performance and 4 efficiency cores, 32 GiB, SSD), nucleus release builds;
PostgreSQL 18.7 native (Homebrew), a cluster of its own tuned for the
machine by `bench/pg.py` (shared_buffers 8 GB, parallel workers on the
cores) — a stronger baseline than the Docker image of the runs before
§M14.31, whose numbers are in PLAN.md's step notes.  The nucleus server
gets PostgreSQL's `shared_buffers` as its page cache (`--cache`), and
both systems `VACUUM ANALYZE` after a load (PLAN.md §M14.33 R3).

**The suite** (`bash bench/all.sh suite`; `bench/run.py --engines
btree,lsm`, 1,000,000 rows, each statement cold — the server just
restarted — and warm; the table a B+tree's, and an LSM tree's, PLAN.md
§M14.28 L5):

| run | nucleus (ms) | nucleus (lsm) (ms) | postgresql (ms) | nucleus / postgresql | nucleus (lsm) / postgresql |
|---|---:|---:|---:|---:|---:|
| load (INSERT … SELECT) | 840 [838–847] ±0% | 808 [801–822] ±1% | 1,643 [988–1,752] ±28% ⚠ | 0.51× | 0.49× |
| count(*) (cold) | 9.40 [9.33–9.99] ±3% | 16.5 [16.1–17.3] ±3% | 28.5 [27.0–29.1] ±4% | 0.33× | 0.58× |
| count(*) | 6.52 [6.32–6.84] ±3% | 6.42 [6.24–6.63] ±2% | 16.0 [15.7–16.0] ±1% | 0.41× | 0.40× |
| filtered count (cold) | 17.7 [17.5–18.1] ±1% | 24.4 [24.3–26.6] ±4% | 22.7 [22.1–23.1] ±2% | 0.78× | ≈ (1.07×) |
| filtered count | 9.07 [8.66–9.41] ±4% | 8.85 [8.18–10.2] ±9% | 16.6 [16.3–16.9] ±1% | 0.55× | 0.53× |
| sum (cold) | 10.9 [10.7–11.2] ±2% | 18.0 [17.8–18.4] ±1% | 21.2 [20.5–22.4] ±3% | 0.51× | 0.85× |
| sum | 8.29 [7.19–8.49] ±7% | 7.90 [7.62–8.12] ±3% | 15.8 [15.7–16.5] ±2% | 0.53× | 0.50× |
| group by (1000 groups) (cold) | 15.9 [15.9–16.4] ±1% | 22.9 [22.6–24.1] ±3% | 38.3 [37.3–40.1] ±3% | 0.42× | 0.60× |
| group by (1000 groups) | 12.6 [12.5–13.4] ±3% | 12.8 [12.5–13.6] ±3% | 31.9 [31.7–32.6] ±1% | 0.39× | 0.40× |
| sort (cold) | 71.7 [69.0–75.2] ±3% | 75.5 [72.4–81.3] ±5% | 142 [140–144] ±1% | 0.50× | 0.53× |
| sort | 64.5 [63.3–77.4] ±9% | 63.7 [62.8–77.7] ±10% | 128 [127–130] ±1% | 0.50× | 0.50× |
| self-join (cold) | 70.2 [67.8–73.0] ±3% | 77.7 [75.7–84.7] ±4% | 123 [118–128] ±3% | 0.57× | 0.63× |
| self-join | 60.6 [59.9–61.9] ±1% | 60.5 [59.3–66.5] ±5% | 112 [108–114] ±3% | 0.54× | 0.54× |
| point reads (1000 by key) (cold) | 26.6 [26.2–27.0] ±1% | 27.6 [27.3–27.7] ±1% | 30.5 [30.0–31.3] ±2% | 0.87× | 0.90× |
| point reads (1000 by key) | 24.2 [23.7–24.2] ±1% | 24.8 [24.4–24.9] ±1% | 23.1 [23.0–24.0] ±2% | ≈ (1.05×) | ≈ (1.08×) |
| update 25% | 463 [460–474] ±1% | 577 [573–580] ±0% | 893 [856–1,041] ±9% | 0.52× | 0.65× |
| delete 10% | 62.6 [62.2–63.3] ±1% | 97.8 [96.2–99.5] ±1% | 65.7 [64.5–66.2] ±1% | ≈ (0.95×) | 1.49× |
| count after writes | 9.27 [9.08–9.37] ±1% | 16.4 [16.2–16.6] ±1% | 15.3 [14.7–15.8] ±3% | 0.61× | ≈ (1.07×) |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 0.1.0, nucleus (lsm) 0.1.0, postgresql 18.7 (Homebrew) — nucleus 9842ac249 — 2026-12-05T08:51:53+00:00

Against the native, tuned PostgreSQL, reads by key are even with its
time (1.05×, the intervals overlapping; cold 0.87×; nucleus reached by
its Unix socket, as `psql` reaches PostgreSQL — `nucleus server
--socket`), the scans, groupings, sorts and joins 0.33–0.57× (the cold
filtered count 0.78×), an `UPDATE` of a quarter of the rows 0.52×, and
a `DELETE` of a tenth even, 0.95× (the lag of issue #7, 1.44×, gone).
An LSM table reads warm as the B+tree's (within 1.02×; updates 1.25×);
cold, after its blocks left the cache, 1.04–1.76× (each block
decompressed, issue #13), after the writes 1.77× (even with
PostgreSQL's, 1.07×; issue #11), and its `DELETE` 1.49× PostgreSQL's
(issue #12).

**Where a read by key goes** (`bash bench/all.sh phases`;
`crates/sql/tests/statement_phases.rs`, PLAN.md §M14.33 R1): the
suite's `SELECT s FROM b WHERE id = <n>` on its million rows, in the
process, phase by phase, and the operating system's round trip on
loopback TCP (how `nucleus sql -h` reaches the server) and on a Unix
socket (how `psql` reaches PostgreSQL here):

| phases | nucleus (µs) |
|---|---:|
| a read by key, literal, in the process | 8.12 [8.06–8.15] ±0% |
| parsing it | 0.955 [0.947–0.968] ±1% |
| a read by key, a parameter, in the process | 18.1 [18.0–18.3] ±1% |
| a read by key, the same text again, in the process | 5.54 [5.51–5.57] ±0% |
| EXPLAIN of it (binding and planning), in the process | 15.5 [15.2–15.6] ±1% |
| SELECT 1, in the process | 4.62 [4.60–4.78] ±2% |
| a round trip, loopback TCP | 15.7 [15.7–15.7] ±0% |
| a round trip, Unix socket | 5.32 [5.16–5.39] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T08:54:49+00:00

A read by key with its key inline is run as its shape, the key a
parameter (PLAN.md §M14.33 R2a), so every key shares one plan: binding
and planning (15.5 µs) are paid once, not by every literal.  A
parameter through `Session::run` without its text (the in-process API)
still plans each call.  The transport is the other part: loopback TCP's
round trip costs 10 µs more than a Unix socket's, which the suite now
uses (R2b).

**Results into numpy** (`bash bench/all.sh python`; `bench/embedded/python.py`,
the embedded edition in the process and the driver over loopback TCP):

| python | nucleus |
|---|---:|
| SELECT 1, in the process, µs | 9.58 [9.58–9.71] ±1% |
| SELECT 1, loopback TCP to nucleus server, µs | 29.0 [28.6–29.7] ±2% |
| 1,000,000 rows of two columns into numpy, in the process, ms | 20.4 [19.9–20.9] ±2% |
| 1,000,000 rows of two columns into numpy, in the process, a column table, ms | 10.9 [10.8–11.0] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus — nucleus 9842ac249+changes — 2026-12-05T22:04:21+00:00

## TPC-H

`bench/tpch.py` (§M14.20 V10): TPC-H's schema, its data generated from a
fixed seed with the specification's sizes, keys and distributions
(`bench/tpch_data.py`; not `dbgen`'s text), primary keys and indexes on
the foreign keys' columns on both systems, the 22 queries with their
validation parameters (`bench/tpch_queries.py`), each nucleus run's
results compared with PostgreSQL's (numbers to cents).  nucleus runs as
its own server, driven by `nucleus sql -h` (loads by its `\copy`) and
read back by the Python driver, with every table in rows, and with all
but `region` and `nation` in columns; PostgreSQL natively, as above.
`bash bench/all.sh tpch` (SF 1):

| tpch | nucleus (row) | nucleus (column) | postgresql | nucleus (row) / postgresql | nucleus (column) / postgresql |
|---|---:|---:|---:|---:|---:|
| Q1 (cold), ms | 224 [218–264] ±8% | 146 [141–153] ±4% | 505 [501–517] ±1% | 0.44× | 0.29× |
| Q1, ms | 174 [165–176] ±2% | 106 [98.1–107] ±4% | 471 [469–485] ±2% | 0.37× | 0.23× |
| Q2 (cold), ms | 31.2 [30.8–34.3] ±4% | 32.2 [31.1–33.6] ±3% | 162 [159–168] ±2% | 0.19× | 0.20× |
| Q2, ms | 21.1 [19.6–21.7] ±4% | 17.8 [17.3–19.3] ±4% | 89.8 [86.1–97.2] ±5% | 0.24× | 0.20× |
| Q3 (cold), ms | 228 [219–245] ±5% | 92.6 [92.0–94.7] ±1% | 428 [414–429] ±2% | 0.53× | 0.22× |
| Q3, ms | 124 [118–130] ±4% | 41.2 [40.9–41.5] ±1% | 254 [253–255] ±0% | 0.49× | 0.16× |
| Q4 (cold), ms | 121 [120–123] ±1% | 74.2 [73.7–78.6] ±3% | 154 [152–155] ±1% | 0.79× | 0.48× |
| Q4, ms | 59.0 [57.2–60.6] ±3% | 35.6 [35.2–37.5] ±3% | 75.5 [73.8–75.6] ±1% | 0.78× | 0.47× |
| Q5 (cold), ms | 193 [191–198] ±2% | 93.2 [88.1–95.8] ±3% | 249 [246–273] ±4% | 0.78× | 0.37× |
| Q5, ms | 122 [121–131] ±3% | 40.7 [39.8–41.5] ±2% | 139 [129–143] ±4% | ≈ (0.88×) | 0.29× |
| Q6 (cold), ms | 149 [144–156] ±3% | 58.4 [56.6–61.3] ±3% | 165 [162–186] ±6% | 0.90× | 0.35× |
| Q6, ms | 89.8 [85.9–92.2] ±3% | 18.7 [18.0–18.8] ±2% | 92.7 [92.3–97.7] ±2% | ≈ (0.97×) | 0.20× |
| Q7 (cold), ms | 204 [202–223] ±4% | 103 [102–104] ±1% | 1,001 [997–1,014] ±1% | 0.20× | 0.10× |
| Q7, ms | 115 [110–121] ±3% | 51.5 [50.7–53.3] ±2% | 362 [358–367] ±1% | 0.32× | 0.14× |
| Q8 (cold), ms | 123 [122–148] ±9% | 107 [105–123] ±7% | 168 [165–169] ±1% | 0.73× | 0.64× |
| Q8, ms | 68.7 [66.1–71.2] ±3% | 41.9 [40.2–42.5] ±2% | 65.8 [64.2–66.6] ±2% | ≈ (1.04×) | 0.64× |
| Q9 (cold), ms | 375 [367–387] ±2% | 239 [238–257] ±3% | 823 [817–855] ±2% | 0.46× | 0.29× |
| Q9, ms | 280 [279–287] ±1% | 165 [163–171] ±2% | 608 [604–632] ±2% | 0.46× | 0.27× |
| Q10 (cold), ms | 182 [179–203] ±5% | 143 [141–150] ±3% | 202 [201–204] ±1% | ≈ (0.90×) | 0.71× |
| Q10, ms | 112 [112–117] ±2% | 82.2 [81.4–88.2] ±3% | 126 [123–127] ±1% | 0.89× | 0.65× |
| Q11 (cold), ms | 37.5 [36.2–38.8] ±3% | 19.7 [19.5–20.8] ±3% | 79.6 [75.9–84.2] ±4% | 0.47× | 0.25× |
| Q11, ms | 28.3 [27.7–29.7] ±3% | 14.0 [13.7–14.3] ±2% | 30.6 [28.8–31.5] ±4% | ≈ (0.92×) | 0.46× |
| Q12 (cold), ms | 212 [209–220] ±2% | 77.5 [76.1–89.9] ±7% | 227 [225–229] ±1% | ≈ (0.93×) | 0.34× |
| Q12, ms | 132 [132–147] ±5% | 32.0 [30.5–32.2] ±3% | 141 [140–147] ±2% | ≈ (0.94×) | 0.23× |
| Q13 (cold), ms | 111 [110–113] ±1% | 94.6 [93.7–97.6] ±2% | 508 [507–571] ±5% | 0.22× | 0.19× |
| Q13, ms | 89.5 [88.4–91.9] ±1% | 59.7 [59.3–64.6] ±4% | 402 [400–414] ±1% | 0.22× | 0.15× |
| Q14 (cold), ms | 149 [147–151] ±1% | 53.9 [53.2–56.4] ±2% | 217 [216–220] ±1% | 0.69× | 0.25× |
| Q14, ms | 93.9 [93.3–98.2] ±2% | 21.9 [21.0–23.4] ±4% | 166 [166–169] ±1% | 0.57× | 0.13× |
| Q15 (cold), ms | 155 [152–175] ±6% | 62.4 [61.1–63.4] ±2% | 186 [185–190] ±1% | 0.83× | 0.34× |
| Q15, ms | 98.8 [92.1–109] ±6% | 23.2 [22.7–24.4] ±3% | 112 [111–115] ±1% | 0.88× | 0.21× |
| Q16 (cold), ms | 95.8 [95.5–102] ±3% | 83.7 [82.0–85.8] ±2% | 100 [99.6–101] ±0% | ≈ (0.95×) | 0.83× |
| Q16, ms | 77.3 [76.5–78.1] ±1% | 66.3 [66.1–66.6] ±0% | 90.9 [90.6–91.0] ±0% | 0.85× | 0.73× |
| Q17 (cold), ms | 19.4 [18.5–22.0] ±7% | 38.5 [38.1–38.9] ±1% | 476 [470–495] ±2% | 0.04× | 0.08× |
| Q17, ms | 10.4 [9.95–10.7] ±3% | 9.72 [9.63–10.4] ±3% | 346 [335–350] ±2% | 0.03× | 0.03× |
| Q18 (cold), ms | 282 [280–286] ±1% | 176 [174–186] ±3% | 2,544 [2,528–2,590] ±1% | 0.11× | 0.07× |
| Q18, ms | 222 [216–226] ±2% | 142 [140–144] ±1% | 2,505 [2,503–2,527] ±0% | 0.09× | 0.06× |
| Q19 (cold), ms | 34.9 [34.7–40.9] ±7% | 49.6 [49.0–51.5] ±2% | 44.1 [42.0–46.5] ±4% | 0.79× | 1.12× |
| Q19, ms | 13.2 [12.7–13.5] ±3% | 15.4 [14.6–16.9] ±5% | 17.8 [17.7–19.1] ±3% | 0.74× | 0.86× |
| Q20 (cold), ms | 111 [109–112] ±1% | 100 [99.4–106] ±3% | 206 [205–216] ±2% | 0.54× | 0.49× |
| Q20, ms | 45.7 [44.4–46.8] ±2% | 33.6 [33.3–35.1] ±2% | 57.9 [56.5–69.3] ±9% | 0.79× | 0.58× |
| Q21 (cold), ms | 261 [257–286] ±4% | 152 [150–153] ±1% | 913 [905–981] ±3% | 0.29× | 0.17× |
| Q21, ms | 183 [181–186] ±1% | 92.3 [91.7–94.6] ±1% | 261 [259–266] ±1% | 0.70× | 0.35× |
| Q22 (cold), ms | 37.0 [35.8–37.6] ±2% | 26.6 [26.2–27.3] ±2% | 45.5 [45.0–46.9] ±2% | 0.81× | 0.58× |
| Q22, ms | 20.4 [19.9–21.2] ±2% | 14.1 [13.8–14.3] ±2% | 34.7 [34.1–36.2] ±2% | 0.59× | 0.41× |
| load, s | 15.2 [14.5–16.0] ±4% | 13.8 [13.8–14.1] ±1% | 21.1 [20.6–22.0] ±3% | 0.72× | 0.66× |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus (row) 0.1.0, nucleus (column) 0.1.0, postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T08:55:14+00:00

Every result agrees with PostgreSQL's.  Column tables 0.26× PostgreSQL's
time in the geometric mean of the warm runs (cold 0.30×), faster on all
22 queries; row tables 0.50× (cold 0.46×), faster on 21.  The loads —
`COPY`, the indexes and `VACUUM ANALYZE` — 0.72× PostgreSQL's in rows,
0.66× in columns (1.21× and 1.03× in the F1-end run: issue #4).

Where the time goes against the tuned PostgreSQL:

- **Column tables**: Q19 the closest, 0.86× (cold 1.12×, the one query
  behind; issue #5): its `OR` of three conjunctions over `part` and
  `lineitem` fetches ~14,000 `lineitem` rows by key from the column
  table, where PostgreSQL reads a heap tuple each; the next, Q16, 0.73×.
- **Row tables**: none behind past the noise — Q8 1.04×, Q6 0.97×, Q12
  0.94×, Q11 0.92× and Q5 0.88× with the intervals overlapping, where
  `lineitem`'s rows are read for a filter that keeps few of them against
  a PostgreSQL whose 8 GB of buffers hold the whole database and whose
  workers scan it in parallel; cold, every query faster, Q16 the closest
  at 0.95× (the cold lags of the F1-end run, Q12 and Q22 1.23×, Q6
  1.20×, gone: issue #6).

How a step is measured: `bench/phases.py` — the build, the build before
it (`--base`, the commit before built in a worktree into `target/base`)
and with `--pg` PostgreSQL, in turn, round by round, by the method above.
`load` times `COPY`, the indexes and `ANALYZE` on an empty database each
round; `reads` loads, then times each of the 22 queries cold and warm
(and with `--vacuum` again after a `VACUUM`).  `clickbench` loads `hits`
and times its 43 queries the same way, from `bench/clickbench.py`'s
cache (`create.sql`, `queries.sql`, `hits-N.tsv`).  The data is
`bench/tpch.py --data DIR`'s generated `*.tbl` files (SF 1).  The same
build against itself shows no difference (every interval overlapping, 12
of 12 at SF 0.01) — with the systems' order reversed every other round:
in a fixed order a query came out 3–5 % apart from itself.  The script's
header has the commands.

## ClickBench

`bench/clickbench.py` (§M14.20 V10): ClickBench's `hits` table (its
PostgreSQL schema) and 43 queries, from the ClickBench repository at a
fixed commit, on the first million rows of its data, each system's
results checked against the other's (a query whose `LIMIT` may cut ties
differently is reported, not failed).  nucleus and PostgreSQL are driven
as for TPC-H.  `bash bench/all.sh clickbench`:

| clickbench | nucleus (row) | nucleus (column) | postgresql | nucleus (row) / postgresql | nucleus (column) / postgresql |
|---|---:|---:|---:|---:|---:|
| Q0 (cold), ms | 61.0 [59.4–62.5] ±2% | 4.84 [4.77–5.26] ±4% | 115 [113–118] ±2% | 0.53× | 0.04× |
| Q0, ms | 21.1 [20.6–21.7] ±2% | 2.96 [2.43–3.06] ±9% | 25.9 [25.7–26.4] ±1% | 0.81× | 0.11× |
| Q1 (cold), ms | 69.6 [67.6–71.7] ±3% | 5.61 [5.39–5.91] ±3% | 117 [116–118] ±1% | 0.59× | 0.05× |
| Q1, ms | 30.6 [29.8–30.9] ±2% | 3.13 [3.01–3.36] ±4% | 56.0 [55.7–56.8] ±1% | 0.55× | 0.06× |
| Q2 (cold), ms | 70.7 [69.2–72.5] ±2% | 6.16 [5.95–6.53] ±4% | 117 [113–117] ±1% | 0.61× | 0.05× |
| Q2, ms | 31.3 [30.1–32.6] ±3% | 3.31 [3.19–3.51] ±4% | 58.4 [57.9–58.9] ±1% | 0.54× | 0.06× |
| Q3 (cold), ms | 67.1 [65.1–68.0] ±2% | 5.57 [5.36–6.07] ±5% | 118 [116–120] ±1% | 0.57× | 0.05× |
| Q3, ms | 27.0 [26.3–28.5] ±3% | 2.99 [2.78–3.06] ±4% | 52.6 [52.1–53.2] ±1% | 0.51× | 0.06× |
| Q4 (cold), ms | 74.9 [73.0–76.8] ±2% | 13.6 [13.4–14.7] ±4% | 256 [242–265] ±4% | 0.29× | 0.05× |
| Q4, ms | 35.5 [34.6–36.1] ±2% | 10.5 [10.3–12.2] ±7% | 239 [236–244] ±1% | 0.15× | 0.04× |
| Q5 (cold), ms | 75.8 [73.9–78.7] ±2% | 14.3 [13.9–15.0] ±3% | 309 [305–311] ±1% | 0.25× | 0.05× |
| Q5, ms | 37.5 [37.1–38.8] ±2% | 10.6 [10.4–11.3] ±3% | 227 [226–232] ±1% | 0.17× | 0.05× |
| Q6 (cold), ms | 68.5 [65.4–71.0] ±3% | 8.73 [8.56–8.85] ±1% | 114 [112–116] ±1% | 0.60× | 0.08× |
| Q6, ms | 29.5 [29.0–30.5] ±2% | 6.15 [6.07–6.32] ±2% | 53.4 [52.8–56.3] ±3% | 0.55× | 0.12× |
| Q7 (cold), ms | 69.6 [67.3–70.3] ±2% | 5.82 [5.55–6.03] ±3% | 115 [114–117] ±1% | 0.60× | 0.05× |
| Q7, ms | 30.9 [30.4–32.7] ±3% | 3.05 [2.96–3.16] ±2% | 56.0 [55.5–56.6] ±1% | 0.55× | 0.05× |
| Q8 (cold), ms | 82.5 [81.0–84.7] ±2% | 22.2 [21.5–23.1] ±3% | 396 [384–403] ±2% | 0.21× | 0.06× |
| Q8, ms | 44.2 [42.9–44.6] ±2% | 19.0 [18.6–19.3] ±2% | 370 [366–371] ±1% | 0.12× | 0.05× |
| Q9 (cold), ms | 123 [118–137] ±6% | 58.5 [57.5–60.3] ±2% | 459 [456–468] ±1% | 0.27× | 0.13× |
| Q9, ms | 83.6 [81.5–85.4] ±2% | 53.4 [51.9–55.7] ±3% | 384 [381–391] ±1% | 0.22× | 0.14× |
| Q10 (cold), ms | 71.6 [70.1–78.9] ±5% | 8.66 [8.52–8.88] ±2% | 120 [117–120] ±1% | 0.60× | 0.07× |
| Q10, ms | 31.3 [30.9–33.0] ±3% | 5.31 [4.94–5.41] ±4% | 58.6 [58.2–59.1] ±1% | 0.53× | 0.09× |
| Q11 (cold), ms | 71.5 [70.5–74.0] ±2% | 9.12 [8.82–9.45] ±3% | 119 [119–121] ±1% | 0.60× | 0.08× |
| Q11, ms | 33.7 [33.5–36.6] ±4% | 5.47 [5.26–5.80] ±4% | 59.1 [58.4–60.2] ±1% | 0.57× | 0.09× |
| Q12 (cold), ms | 74.2 [73.2–78.0] ±3% | 13.8 [13.5–14.5] ±3% | 128 [127–129] ±1% | 0.58× | 0.11× |
| Q12, ms | 36.8 [36.4–38.1] ±2% | 9.94 [9.80–10.0] ±1% | 65.7 [65.1–67.1] ±1% | 0.56× | 0.15× |
| Q13 (cold), ms | 88.2 [86.5–92.0] ±2% | 23.8 [23.4–24.6] ±2% | 132 [131–139] ±2% | 0.67× | 0.18× |
| Q13, ms | 47.5 [47.2–49.3] ±2% | 18.0 [17.6–18.9] ±3% | 74.0 [73.8–80.8] ±4% | 0.64× | 0.24× |
| Q14 (cold), ms | 74.9 [74.4–77.5] ±2% | 15.1 [14.9–15.5] ±1% | 121 [120–140] ±7% | 0.62× | 0.12× |
| Q14, ms | 38.4 [37.3–39.0] ±2% | 10.9 [10.6–11.3] ±2% | 60.5 [59.6–60.9] ±1% | 0.64× | 0.18× |
| Q15 (cold), ms | 81.2 [79.9–82.1] ±1% | 20.6 [20.2–21.2] ±2% | 250 [248–261] ±3% | 0.32× | 0.08× |
| Q15, ms | 42.0 [41.3–42.8] ±1% | 16.8 [16.6–17.2] ±1% | 238 [236–251] ±2% | 0.18× | 0.07× |
| Q16 (cold), ms | 95.2 [93.4–95.9] ±1% | 31.8 [30.1–33.6] ±5% | 325 [324–325] ±0% | 0.29× | 0.10× |
| Q16, ms | 58.7 [58.4–58.9] ±0% | 26.5 [25.9–27.0] ±2% | 226 [223–235] ±2% | 0.26× | 0.12× |
| Q17 (cold), ms | 89.8 [89.7–98.0] ±4% | 26.4 [25.6–26.9] ±2% | 131 [129–133] ±1% | 0.69× | 0.20× |
| Q17, ms | 53.4 [52.9–53.6] ±1% | 21.0 [20.6–21.5] ±2% | 74.0 [72.8–81.4] ±5% | 0.72× | 0.28× |
| Q18 (cold), ms | 183 [179–185] ±1% | 127 [125–148] ±7% | 494 [491–496] ±0% | 0.37× | 0.26× |
| Q18, ms | 144 [142–146] ±1% | 116 [115–130] ±5% | 394 [391–401] ±1% | 0.36× | 0.29× |
| Q19 (cold), ms | 73.8 [71.9–77.7] ±3% | 3.95 [3.93–4.06] ±1% | 115 [113–116] ±1% | 0.64× | 0.03× |
| Q19, ms | 33.5 [33.3–34.5] ±1% | 2.95 [2.89–2.99] ±1% | 52.1 [51.4–52.4] ±1% | 0.64× | 0.06× |
| Q20 (cold), ms | 81.2 [79.2–82.9] ±2% | 25.4 [24.8–25.7] ±2% | 121 [120–121] ±1% | 0.67× | 0.21× |
| Q20, ms | 37.6 [37.3–38.5] ±1% | 6.96 [6.49–7.11] ±4% | 65.9 [65.8–66.5] ±0% | 0.57× | 0.11× |
| Q21 (cold), ms | 87.4 [83.0–101] ±8% | 25.6 [25.1–26.6] ±3% | 125 [121–126] ±2% | 0.70× | 0.20× |
| Q21, ms | 43.3 [42.4–44.0] ±1% | 6.29 [5.91–7.05] ±7% | 66.4 [65.6–68.7] ±2% | 0.65× | 0.09× |
| Q22 (cold), ms | 91.8 [91.0–93.0] ±1% | 35.8 [34.6–37.0] ±2% | 124 [122–126] ±1% | 0.74× | 0.29× |
| Q22, ms | 46.3 [44.7–46.6] ±2% | 6.72 [6.57–6.78] ±1% | 70.5 [69.9–75.5] ±3% | 0.66× | 0.10× |
| Q23 (cold), ms | 90.5 [90.2–111] ±9% | 33.5 [32.6–34.5] ±2% | 122 [120–123] ±1% | 0.74× | 0.28× |
| Q23, ms | 47.2 [45.7–52.2] ±5% | 7.68 [7.47–7.89] ±2% | 65.7 [65.2–66.2] ±1% | 0.72× | 0.12× |
| Q24 (cold), ms | 71.8 [70.0–78.0] ±4% | 11.9 [11.7–12.5] ±2% | 116 [115–118] ±1% | 0.62× | 0.10× |
| Q24, ms | 34.2 [33.3–41.8] ±10% | 5.04 [4.97–5.42] ±4% | 58.3 [57.5–62.8] ±4% | 0.59× | 0.09× |
| Q25 (cold), ms | 70.4 [70.0–73.2] ±2% | 12.8 [12.0–12.9] ±3% | 121 [117–122] ±1% | 0.58× | 0.11× |
| Q25, ms | 32.7 [32.3–33.5] ±2% | 6.51 [6.29–6.76] ±3% | 58.6 [58.3–60.2] ±1% | 0.56× | 0.11× |
| Q26 (cold), ms | 71.8 [71.1–73.3] ±1% | 13.3 [12.9–14.8] ±6% | 117 [116–120] ±2% | 0.61× | 0.11× |
| Q26, ms | 34.7 [34.5–34.8] ±0% | 6.72 [6.45–6.98] ±4% | 58.3 [58.0–59.3] ±1% | 0.60× | 0.12× |
| Q27 (cold), ms | 102 [101–105] ±2% | 52.3 [51.0–53.5] ±2% | 128 [127–129] ±1% | 0.80× | 0.41× |
| Q27, ms | 64.0 [61.7–64.4] ±2% | 36.2 [34.3–38.6] ±4% | 78.0 [77.6–78.2] ±0% | 0.82× | 0.46× |
| Q28 (cold), ms | 269 [263–281] ±3% | 221 [219–224] ±1% | 623 [619–682] ±4% | 0.43× | 0.35× |
| Q28, ms | 237 [224–240] ±3% | 210 [207–232] ±5% | 597 [595–608] ±1% | 0.40× | 0.35× |
| Q29 (cold), ms | 101 [98.3–109] ±4% | 43.1 [41.0–43.7] ±2% | 164 [162–166] ±1% | 0.61× | 0.26× |
| Q29, ms | 64.6 [62.5–68.2] ±3% | 38.4 [37.2–38.8] ±2% | 124 [124–125] ±0% | 0.52× | 0.31× |
| Q30 (cold), ms | 86.0 [85.1–88.5] ±2% | 19.7 [19.1–20.2] ±2% | 121 [120–121] ±0% | 0.71× | 0.16× |
| Q30, ms | 47.6 [46.6–47.7] ±1% | 15.0 [14.7–16.6] ±5% | 63.9 [62.9–64.1] ±1% | 0.74× | 0.24× |
| Q31 (cold), ms | 98.2 [96.8–98.8] ±1% | 31.8 [31.2–32.3] ±1% | 135 [134–140] ±2% | 0.73× | 0.23× |
| Q31, ms | 56.7 [56.3–57.7] ±1% | 26.3 [25.7–27.5] ±3% | 77.9 [75.6–78.6] ±2% | 0.73× | 0.34× |
| Q32 (cold), ms | 333 [330–339] ±1% | 278 [273–298] ±4% | 821 [810–835] ±1% | 0.41× | 0.34× |
| Q32, ms | 295 [292–307] ±2% | 264 [259–269] ±1% | 747 [742–762] ±1% | 0.40× | 0.35× |
| Q33 (cold), ms | 180 [175–183] ±2% | 121 [121–123] ±1% | 358 [356–366] ±1% | 0.50× | 0.34× |
| Q33, ms | 136 [135–138] ±1% | 105 [104–106] ±1% | 325 [323–336] ±2% | 0.42× | 0.32× |
| Q34 (cold), ms | 188 [186–191] ±1% | 133 [130–135] ±2% | 360 [358–367] ±1% | 0.52× | 0.37× |
| Q34, ms | 148 [146–149] ±1% | 114 [114–117] ±1% | 330 [328–347] ±3% | 0.45× | 0.35× |
| Q35 (cold), ms | 91.2 [89.9–92.0] ±1% | 31.4 [29.4–31.6] ±3% | 138 [136–154] ±6% | 0.66× | 0.23× |
| Q35, ms | 55.4 [53.7–63.3] ±7% | 28.5 [28.2–29.0] ±1% | 86.4 [85.1–88.0] ±1% | 0.64× | 0.33× |
| Q36 (cold), ms | 136 [135–140] ±1% | 66.2 [65.2–69.0] ±2% | 190 [188–212] ±5% | 0.72× | 0.35× |
| Q36, ms | 94.6 [93.2–99.7] ±3% | 54.2 [53.8–57.4] ±3% | 138 [134–139] ±1% | 0.69× | 0.39× |
| Q37 (cold), ms | 92.8 [91.8–95.8] ±2% | 19.2 [18.7–20.4] ±3% | 129 [127–131] ±1% | 0.72× | 0.15× |
| Q37, ms | 54.8 [54.2–55.3] ±1% | 16.1 [15.3–16.7] ±3% | 74.9 [73.7–75.4] ±1% | 0.73× | 0.21× |
| Q38 (cold), ms | 87.8 [85.3–90.2] ±3% | 17.9 [17.4–18.4] ±2% | 128 [126–137] ±4% | 0.69× | 0.14× |
| Q38, ms | 49.2 [48.1–49.3] ±1% | 9.40 [8.83–9.56] ±3% | 65.9 [64.4–67.3] ±2% | 0.75× | 0.14× |
| Q39 (cold), ms | 249 [245–249] ±1% | 184 [183–200] ±4% | 396 [394–401] ±1% | 0.63× | 0.46× |
| Q39, ms | 201 [199–206] ±2% | 164 [160–170] ±3% | 347 [340–369] ±3% | 0.58× | 0.47× |
| Q40 (cold), ms | 88.1 [87.1–89.3] ±1% | 13.9 [13.5–14.3] ±2% | 132 [130–134] ±1% | 0.67× | 0.11× |
| Q40, ms | 52.2 [51.9–57.9] ±5% | 9.78 [9.62–10.3] ±3% | 85.8 [85.2–92.5] ±4% | 0.61× | 0.11× |
| Q41 (cold), ms | 91.1 [88.6–92.4] ±2% | 11.6 [11.2–13.8] ±9% | 132 [130–133] ±1% | 0.69× | 0.09× |
| Q41, ms | 53.2 [52.3–53.4] ±1% | 8.49 [7.93–9.46] ±7% | 84.0 [83.7–84.4] ±0% | 0.63× | 0.10× |
| Q42 (cold), ms | 91.6 [90.4–96.1] ±3% | 22.1 [20.6–22.4] ±4% | 145 [143–146] ±1% | 0.63× | 0.15× |
| Q42, ms | 54.4 [54.0–54.5] ±0% | 17.5 [16.3–18.3] ±4% | 86.2 [85.7–96.8] ±5% | 0.63× | 0.20× |
| load, s | 6.15 [5.78–6.19] ±3% | 5.94 [5.92–6.02] ±1% | 7.06 [6.96–7.16] ±1% | 0.87× | 0.84× |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus (row) 0.1.0, nucleus (column) 0.1.0, postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T09:04:23+00:00

Every result agrees, but for ties at a `LIMIT`.  A column table 0.14× of
PostgreSQL's time in the geometric mean of the warm runs (cold 0.13×),
faster on all 43 queries (Q23, `SELECT *` … `ORDER BY` a large text,
now 0.07× of its time before the sweep's late materialization, PLAN.md §M14.33 S6); a row
table 0.50× (cold 0.55×), faster on all 43 too, warm and cold (in the
F1-end run Q0, a `count(*)`, was even and eight queries cold behind by
up to 1.12×: issue #6).  The loads 0.87× in rows, 0.84× in columns
(1.16× and 1.00× in the F1-end run: issue #4).

## Time series

`bench/tsbs.py` (§M17 TS7): TSBS's `cpu-only` use case (the Time Series
Benchmark Suite, its documentation's description; the data made by the
script, not its generator) — 100 hosts, ten CPU metrics each every 10 s
for 24 hours (864,000 rows, each metric a random walk in [0, 100] of full
precision), an index on `(hostname, time)` — and its query types written
once for both systems with `date_bin`: single-groupby (1 or 5 metrics, 1
or 8 hosts, 1 or 12 hours, by minute), cpu-max-all, double-groupby
(every host, 12 hours, by hour and host), high-cpu, lastpoint (`DISTINCT
ON`) and groupby-orderby-limit.  Each system's answers checked against
the other's.  `bash bench/all.sh tsbs`:

| tsbs | nucleus (row) | nucleus (column) | postgresql | nucleus (row) / postgresql | nucleus (column) / postgresql |
|---|---:|---:|---:|---:|---:|
| single-groupby-1-1-1 (cold), ms | 1.84 [1.79–1.95] ±4% | 2.16 [1.90–2.22] ±8% | 3.29 [2.75–3.65] ±10% ⚠ | 0.56× | 0.66× |
| single-groupby-1-1-1, ms | 0.656 [0.621–0.699] ±4% | 1.22 [1.20–1.24] ±1% | 0.259 [0.223–0.368] ±23% ⚠ | 2.53× | 4.71× |
| single-groupby-1-1-12 (cold), ms | 17.9 [17.5–18.8] ±3% | 6.15 [5.90–6.54] ±4% | 15.8 [15.3–16.8] ±4% | 1.14× | 0.39× |
| single-groupby-1-1-12, ms | 6.93 [6.55–7.25] ±4% | 4.14 [3.95–4.32] ±4% | 3.32 [3.16–3.41] ±3% | 2.09× | 1.25× |
| single-groupby-1-8-1 (cold), ms | 5.94 [5.69–5.99] ±3% | 2.18 [2.09–2.55] ±10% | 4.17 [4.12–4.40] ±3% | 1.42× | 0.52× |
| single-groupby-1-8-1, ms | 3.67 [3.44–4.68] ±13% ⚠ | 1.23 [1.14–1.62] ±16% ⚠ | 0.933 [0.859–1.23] ±15% ⚠ | 3.94× | ≈ (1.32×) |
| single-groupby-5-1-1 (cold), ms | 2.08 [2.00–2.22] ±4% | 3.10 [2.93–3.51] ±8% | 3.39 [3.24–3.67] ±5% | 0.61× | ≈ (0.92×) |
| single-groupby-5-1-1, ms | 0.844 [0.794–0.878] ±4% | 1.74 [1.36–1.78] ±11% ⚠ | 0.270 [0.248–0.300] ±7% | 3.13× | 6.43× |
| single-groupby-5-1-12 (cold), ms | 19.7 [19.2–19.7] ±1% | 12.2 [11.5–13.2] ±5% | 17.5 [16.7–18.5] ±4% | 1.13× | 0.70× |
| single-groupby-5-1-12, ms | 8.59 [8.42–9.30] ±4% | 7.64 [6.84–8.44] ±8% | 3.77 [3.43–3.93] ±6% | 2.28× | 2.03× |
| single-groupby-5-8-1 (cold), ms | 6.42 [6.20–6.55] ±2% | 3.69 [3.31–4.05] ±8% | 4.40 [3.91–4.52] ±7% | 1.46× | ≈ (0.84×) |
| single-groupby-5-8-1, ms | 4.07 [3.89–4.39] ±5% | 2.06 [1.93–2.20] ±5% | 1.07 [0.960–1.38] ±15% ⚠ | 3.81× | 1.93× |
| cpu-max-all-8 (cold), ms | 24.6 [23.7–26.6] ±5% | 11.0 [10.8–12.2] ±5% | 17.8 [15.9–18.1] ±6% | 1.38× | 0.62× |
| cpu-max-all-8, ms | 17.9 [16.8–19.0] ±5% | 5.54 [5.16–5.92] ±5% | 8.55 [8.09–8.72] ±3% | 2.09× | 0.65× |
| double-groupby-1 (cold), ms | 28.5 [26.3–29.8] ±5% | 14.7 [13.8–16.9] ±8% | 193 [190–201] ±2% | 0.15× | 0.08× |
| double-groupby-1, ms | 21.4 [20.7–21.9] ±2% | 12.0 [11.3–13.1] ±6% | 167 [164–172] ±2% | 0.13× | 0.07× |
| double-groupby-5 (cold), ms | 36.5 [35.3–36.9] ±2% | 26.2 [24.1–28.9] ±8% | 218 [208–220] ±3% | 0.17× | 0.12× |
| double-groupby-5, ms | 27.2 [26.7–28.2] ±2% | 18.6 [17.8–21.3] ±7% | 186 [182–187] ±1% | 0.15× | 0.10× |
| double-groupby-all (cold), ms | 43.9 [42.9–46.9] ±4% | 36.2 [33.8–38.1] ±5% | 228 [226–239] ±2% | 0.19× | 0.16× |
| double-groupby-all, ms | 34.8 [33.9–36.8] ±4% | 26.0 [25.6–29.8] ±6% | 201 [198–208] ±2% | 0.17× | 0.13× |
| high-cpu-all (cold), ms | 33.1 [31.7–33.6] ±2% | 13.4 [12.8–15.8] ±9% | 29.8 [28.1–31.9] ±5% | ≈ (1.11×) | 0.45× |
| high-cpu-all, ms | 24.6 [23.9–26.8] ±5% | 11.2 [10.4–12.6] ±7% | 18.8 [17.9–19.9] ±5% | 1.31× | 0.60× |
| high-cpu-1 (cold), ms | 15.3 [14.8–16.3] ±4% | 4.76 [4.35–5.00] ±6% | 13.9 [13.6–14.7] ±4% | ≈ (1.10×) | 0.34× |
| high-cpu-1, ms | 4.48 [4.45–4.76] ±3% | 2.16 [1.99–2.66] ±14% ⚠ | 2.85 [2.33–2.92] ±9% | 1.57× | ≈ (0.76×) |
| lastpoint (cold), ms | 166 [165–167] ±0% | 157 [155–157] ±1% | 436 [426–446] ±2% | 0.38× | 0.36× |
| lastpoint, ms | 158 [156–168] ±3% | 151 [143–153] ±3% | 380 [377–389] ±1% | 0.42× | 0.40× |
| groupby-orderby-limit (cold), ms | 19.7 [19.4–20.5] ±2% | 6.88 [6.76–7.31] ±3% | 31.8 [30.6–32.2] ±2% | 0.62× | 0.22× |
| groupby-orderby-limit, ms | 12.8 [12.1–14.0] ±6% | 5.21 [4.98–5.32] ±3% | 20.4 [20.3–20.6] ±1% | 0.63× | 0.26× |

| load (COPY, index, VACUUM ANALYZE), s | nucleus (row) | nucleus (column) | postgresql | nucleus (row) / postgresql | nucleus (column) / postgresql |
|---|---:|---:|---:|---:|---:|
| load | 1.94 [1.78–1.98] ±4% | 1.43 [1.41–1.50] ±2% | 1.96 [1.93–2.00] ±1% | ≈ (0.99×) | 0.73× |

Every answer agrees.  A column table 0.69× of PostgreSQL's time in the
geometric mean of the warm runs (cold 0.37×): 7–14× faster on the
double groupbys and 2.5–4× on lastpoint and groupby-orderby-limit,
behind on one host and hour (1.2–1.7 ms, a full scan pruned by time,
against PostgreSQL's index: 4.7–6.4×).  A row table 1.05× (cold 0.63×):
one host's or eight hosts' hour by the index, a range a host (#42: 11–15
→ 0.66–4.1 ms), 2.1–3.2× behind PostgreSQL's 0.26–1.07 ms there — each
row fetched by the index at 1.3 µs (#20).  high-cpu-1 on a column table
now scans the 12 hours' segments (14.5 → 2.16 ms, #43).  On disk: PostgreSQL's table 134 MB
and index 27 MB; nucleus's column table 77.6 MB of segments (the doubles
of full precision by ALP-RD, the times by their differences), 155 MB in
its directory with the index and the log; the row table's directory
377 MB.  DuckDB was not installed here for a third column.

## Graphs

`bench/graphs.py` (§M17 GR4): a graph shaped as LDBC Graphalytics' are —
Graph500's Kronecker (R-MAT) generator as its specification describes it,
scale 16 (65,536 vertices, 16 edges a vertex drawn, the vertex numbers
permuted), made simple and directed (955,025 edges; 18,736 vertices
without one), each edge a weight in (0, 1].  Graphalytics' algorithms as
nucleus's graph functions (Leiden in place of label propagation;
triangles beside them), each answer checked against the definition
computed in plain Python; breadth first also as a recursive query (on
both systems) and as SQL/PGQ `ANY SHORTEST`.  `bash bench/all.sh graphs`:

| graphs | nucleus | postgresql | nucleus / postgresql |
|---|---:|---:|---:|
| pagerank (cold), ms | 73.0 [72.1–74.8] ±1% | — | — |
| pagerank, ms | 66.8 [66.2–67.1] ±1% | — | — |
| components (cold), ms | 74.0 [73.0–74.5] ±1% | — | — |
| components, ms | 65.8 [65.1–66.7] ±1% | — | — |
| bfs (cold), ms | 67.2 [67.0–76.8] ±6% | — | — |
| bfs, ms | 61.8 [61.4–70.6] ±6% | — | — |
| sssp (cold), ms | 80.1 [79.8–81.6] ±1% | — | — |
| sssp, ms | 73.2 [72.5–73.7] ±1% | — | — |
| communities (cold), ms | 309 [298–321] ±3% | — | — |
| communities, ms | 290 [290–295] ±1% | — | — |
| triangles (cold), ms | 161 [158–169] ±3% | — | — |
| triangles, ms | 154 [146–164] ±5% | — | — |
| bfs (ANY SHORTEST) (cold), ms | 357 [356–367] ±1% | — | — |
| bfs (ANY SHORTEST), ms | 350 [345–352] ±1% | — | — |
| bfs (recursive query) (cold), ms | 491 [488–505] ±2% | 393 [385–393] ±1% | 1.25× |
| bfs (recursive query), ms | 474 [465–480] ±1% | 380 [365–387] ±2% | 1.25× |

| load (COPY, ANALYZE, the graph), s | nucleus | postgresql | nucleus / postgresql |
|---|---:|---:|---:|
| load | 0.730 [0.714–0.967] ±14% ⚠ | 1.62 [1.53–1.77] ±5% | 0.45× |

Every answer is the definition's.  A call's floor — the edges read
through their query and the CSR built — is about 59 ms of these (60 ns an
edge); PageRank, components and BFS add a few ms over it, SSSP about 14
(delta-stepping on the cores, §M17 GR6: the search itself 7.5 ms, 10.8 by
Dijkstra's; at scale 18, 3.9 million edges, 27 ms against 49).  Leiden finds
18,776 communities of modularity 0.0841 (an independent Python Louvain:
18,777, 0.0837 — R-MAT graphs have little community structure).
Breadth first through the CSR is 5.7× faster than the same search as SQL/PGQ
`ANY SHORTEST` and 6.1× than PostgreSQL's recursive query; nucleus's
recursive query is 1.25× PostgreSQL's (#45).  NetworkX, igraph and
DuckPGQ were not installed here for further columns.

## Vectors

Against pgvector 0.8 in the native PostgreSQL 18.7 above (its HNSW
builds on the cores: the table's `parallel_workers` set for the build,
PLAN.md §M14.31 P1d), on the same machine.

**Exact nearest neighbours** (`bash bench/all.sh knn`; PLAN.md §M14.12,
`bench/vectors/knn.py`): 100,000 random vectors of 768 dimensions (293
MiB), the ten nearest of 20 queries; nucleus with a 1 GB page cache as
pgvector has `shared_buffers`; numpy's brute force on one core beside
them, every answer checked against numpy's:

| knn | numpy | nucleus | pgvector |
|---|---:|---:|---:|
| search, ms | 41.3 [41.2–41.4] ±0% | 32.8 [31.8–33.3] ±2% | 209 [208–210] ±0% |
| load, s | — | 0.857 [0.852–0.872] ±1% | 34.4 [34.2–34.4] ±0% |
| answers differing from numpy's, count | — | 0.000 [0.000–0.000] ±0% | 0.000 [0.000–0.000] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — numpy 2.5.4, nucleus, pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T09:15:42+00:00

**The HNSW index** (`bash bench/all.sh ann-sift`; PLAN.md §M14.12 V4b,
`bench/ann/sql.py` — the server on a fresh database, the Python driver's
clients each in a process — and `bench/ann/pgvector_ref.py`):
ann-benchmarks' SIFT-1M, `m` 16, `ef_construction` 64, 900,000 rows
indexed at once, then 100,000 inserted by 10 writers (a row a
transaction) while one client searches; 2,000 queries, `SELECT id FROM t
ORDER BY v <-> $1 LIMIT 10`, recall@10, µs a search on one client,
searches a second on 10 (the scheduler's noise: ⚠ is common there).
Both include SQL — parsing, planning, the protocol on a local socket;
"server µs" is `EXPLAIN ANALYZE`'s.  pgvector reaches a recall at a lower
`ef_search`; nucleus needs about 1.5× the `ef` for the same recall, in
less time.

| ann-sift | nucleus | pgvector |
|---|---:|---:|
| load, s | 1.35 [1.34–1.37] ±1% | 1.81 [1.77–1.91] ±4% |
| index build, s | 53.5 [53.0–54.1] ±2% | 68.7 [67.9–73.3] ±5% |
| index, resident, MB | 1,906 [1,860–1,956] ±2% | — |
| index, on disk, MB | 632 [632–632] ±0% | 702 [702–702] ±0% |
| ef 10: recall@10, recall | 0.654 [0.654–0.654] ±0% | 0.729 [0.728–0.731] ±0% |
| ef 10: µs a search, µs | 494 [485–502] ±2% | 354 [328–376] ±7% |
| ef 10: QPS, 10 clients, QPS | 20,336 [19,208–20,574] ±9% | 12,344 [12,102–12,457] ±1% |
| ef 20: recall@10, recall | 0.785 [0.785–0.785] ±0% | — |
| ef 20: µs a search, µs | 242 [239–248] ±3% | — |
| ef 20: QPS, 10 clients, QPS | 18,431 [18,191–18,800] ±5% | — |
| ef 40: recall@10, recall | 0.891 [0.891–0.891] ±0% | 0.927 [0.926–0.928] ±0% |
| ef 40: µs a search, µs | 330 [320–338] ±3% | 706 [682–808] ±8% |
| ef 40: QPS, 10 clients, QPS | 14,736 [12,765–15,070] ±8% | 6,877 [6,013–6,936] ±7% |
| ef 60: recall@10, recall | 0.933 [0.933–0.933] ±0% | — |
| ef 60: µs a search, µs | 412 [403–425] ±3% | — |
| ef 60: QPS, 10 clients, QPS | 12,578 [12,256–12,796] ±3% | — |
| ef 80: recall@10, recall | 0.953 [0.953–0.953] ±0% | — |
| ef 80: µs a search, µs | 484 [477–495] ±2% | — |
| ef 80: QPS, 10 clients, QPS | 10,870 [10,642–11,217] ±4% | — |
| ef 120: recall@10, recall | 0.974 [0.974–0.974] ±0% | — |
| ef 120: µs a search, µs | 622 [613–627] ±1% | — |
| ef 120: QPS, 10 clients, QPS | 8,981 [8,213–9,041] ±4% | — |
| ef 200: recall@10, recall | 0.989 [0.989–0.989] ±0% | 0.993 [0.993–0.993] ±0% |
| ef 200: µs a search, µs | 867 [851–875] ±1% | 2,362 [2,304–2,642] ±7% |
| ef 200: QPS, 10 clients, QPS | 6,651 [6,475–6,728] ±3% | 2,541 [2,531–2,603] ±1% |
| ef 40: server µs a search, µs | 259 [255–263] ±2% | 888 [861–943] ±5% |
| inserts, rows/s, rows/s | 5,941 [5,808–6,012] ±3% | 2,701 [2,654–2,713] ±1% |
| ef 40 during inserts: µs a search, µs | 981 [975–1,089] ±5% | 1,830 [1,773–2,046] ±7% |
| ef 10 after inserts: recall@10, recall | 0.645 [0.644–0.648] ±0% | 0.726 [0.725–0.729] ±0% |
| ef 10 after inserts: µs a search, µs | 350 [270–403] ±18% ⚠ | 372 [344–394] ±7% |
| ef 10 after inserts: QPS, 10 clients, QPS | 15,923 [13,881–17,541] ±11% ⚠ | 11,847 [10,708–12,000] ±7% |
| ef 20 after inserts: recall@10, recall | 0.780 [0.780–0.781] ±0% | — |
| ef 20 after inserts: µs a search, µs | 356 [288–402] ±17% ⚠ | — |
| ef 20 after inserts: QPS, 10 clients, QPS | 14,818 [13,523–16,097] ±9% | — |
| ef 40 after inserts: recall@10, recall | 0.886 [0.886–0.887] ±0% | 0.925 [0.925–0.926] ±0% |
| ef 40 after inserts: µs a search, µs | 408 [399–448] ±7% | 761 [730–870] ±9% |
| ef 40 after inserts: QPS, 10 clients, QPS | 14,605 [11,866–14,937] ±11% ⚠ | 6,518 [6,296–6,670] ±3% |
| ef 60 after inserts: recall@10, recall | 0.930 [0.930–0.931] ±0% | — |
| ef 60 after inserts: µs a search, µs | 426 [410–447] ±5% | — |
| ef 60 after inserts: QPS, 10 clients, QPS | 12,312 [11,842–12,594] ±3% | — |
| ef 80 after inserts: recall@10, recall | 0.952 [0.952–0.953] ±0% | — |
| ef 80 after inserts: µs a search, µs | 496 [491–517] ±4% | — |
| ef 80 after inserts: QPS, 10 clients, QPS | 10,765 [10,489–10,913] ±2% | — |
| ef 120 after inserts: recall@10, recall | 0.972 [0.972–0.972] ±0% | — |
| ef 120 after inserts: µs a search, µs | 639 [623–657] ±3% | — |
| ef 120 after inserts: QPS, 10 clients, QPS | 8,728 [8,092–8,937] ±4% | — |
| ef 200 after inserts: recall@10, recall | 0.988 [0.988–0.988] ±0% | 0.993 [0.993–0.993] ±0% |
| ef 200 after inserts: µs a search, µs | 883 [870–908] ±2% | 2,423 [2,400–2,790] ±8% |
| ef 200 after inserts: QPS, 10 clients, QPS | 6,519 [6,458–6,634] ±6% | 2,426 [2,375–2,494] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus, pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T22:08:59+00:00

**Quantized graphs** (`bash bench/all.sh ann-sift-int8`; PLAN.md
§M14.12 V6a, `WITH (quantize = int8)`, the rows read again for the exact
distances), SIFT-1M as above:

| ann-sift-int8 | nucleus |
|---|---:|
| load, s | 1.37 [1.36–1.40] ±1% |
| index build, s | 27.0 [26.8–27.2] ±1% |
| index, resident, MB | 1,119 [1,111–1,125] ±0% |
| index, on disk, MB | 509 [509–509] ±0% |
| ef 10: recall@10, recall | 0.787 [0.787–0.787] ±0% |
| ef 10: µs a search, µs | 259 [255–272] ±3% |
| ef 10: QPS, 10 clients, QPS | 20,123 [19,718–20,502] ±2% |
| ef 20: recall@10, recall | 0.787 [0.787–0.787] ±0% |
| ef 20: µs a search, µs | 206 [204–213] ±3% |
| ef 20: QPS, 10 clients, QPS | 21,256 [15,705–21,584] ±13% ⚠ |
| ef 40: recall@10, recall | 0.892 [0.892–0.892] ±0% |
| ef 40: µs a search, µs | 246 [243–246] ±2% |
| ef 40: QPS, 10 clients, QPS | 18,737 [18,472–18,930] ±1% |
| ef 60: recall@10, recall | 0.933 [0.933–0.933] ±0% |
| ef 60: µs a search, µs | 279 [277–287] ±2% |
| ef 60: QPS, 10 clients, QPS | 16,769 [16,508–16,912] ±1% |
| ef 80: recall@10, recall | 0.953 [0.953–0.953] ±0% |
| ef 80: µs a search, µs | 326 [323–342] ±2% |
| ef 80: QPS, 10 clients, QPS | 14,898 [14,631–15,245] ±2% |
| ef 120: recall@10, recall | 0.973 [0.973–0.973] ±0% |
| ef 120: µs a search, µs | 412 [404–423] ±2% |
| ef 120: QPS, 10 clients, QPS | 12,825 [12,589–12,905] ±1% |
| ef 200: recall@10, recall | 0.988 [0.988–0.988] ±0% |
| ef 200: µs a search, µs | 545 [544–557] ±1% |
| ef 200: QPS, 10 clients, QPS | 9,940 [9,871–10,042] ±1% |
| ef 40: server µs a search, µs | 197 [195–199] ±1% |
| inserts, rows/s, rows/s | 7,632 [7,580–7,685] ±1% |
| ef 40 during inserts: µs a search, µs | 650 [642–661] ±1% |
| ef 10 after inserts: recall@10, recall | 0.782 [0.780–0.783] ±0% |
| ef 10 after inserts: µs a search, µs | 292 [274–341] ±12% ⚠ |
| ef 10 after inserts: QPS, 10 clients, QPS | 17,144 [13,822–17,806] ±13% ⚠ |
| ef 20 after inserts: recall@10, recall | 0.782 [0.780–0.783] ±0% |
| ef 20 after inserts: µs a search, µs | 269 [249–325] ±13% ⚠ |
| ef 20 after inserts: QPS, 10 clients, QPS | 17,306 [14,687–17,984] ±10% |
| ef 40 after inserts: recall@10, recall | 0.888 [0.887–0.888] ±0% |
| ef 40 after inserts: µs a search, µs | 323 [296–407] ±15% ⚠ |
| ef 40 after inserts: QPS, 10 clients, QPS | 15,569 [9,656–18,823] ±29% ⚠ |
| ef 60 after inserts: recall@10, recall | 0.931 [0.930–0.931] ±0% |
| ef 60 after inserts: µs a search, µs | 321 [293–341] ±6% |
| ef 60 after inserts: QPS, 10 clients, QPS | 16,385 [15,647–16,675] ±3% |
| ef 80 after inserts: recall@10, recall | 0.952 [0.952–0.953] ±0% |
| ef 80 after inserts: µs a search, µs | 338 [330–359] ±4% |
| ef 80 after inserts: QPS, 10 clients, QPS | 14,450 [14,255–14,921] ±2% |
| ef 120 after inserts: recall@10, recall | 0.972 [0.972–0.973] ±0% |
| ef 120 after inserts: µs a search, µs | 424 [417–434] ±2% |
| ef 120 after inserts: QPS, 10 clients, QPS | 12,378 [12,112–12,683] ±5% |
| ef 200 after inserts: recall@10, recall | 0.988 [0.987–0.988] ±0% |
| ef 200 after inserts: µs a search, µs | 567 [561–582] ±2% |
| ef 200 after inserts: QPS, 10 clients, QPS | 9,692 [9,465–9,807] ±4% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus — nucleus 9842ac249+changes — 2026-12-05T22:44:19+00:00

**Filtered searches** (`bash bench/all.sh ann-filtered`; PLAN.md §M14.12
V5, `bench/ann/filtered.py`): the same 1,000,000 rows indexed at once, a
column `a` (0–999, from a hash of the row's id: independent of its
vector) with a B-tree index, `ANALYZE`d; 500 queries, `SELECT id FROM t
WHERE … ORDER BY v <-> $1 LIMIT 10` at `ef_search` 40, recall@10 against
the exact answer among the rows that pass, µs a search on one client;
pgvector with and without `hnsw.iterative_scan = relaxed_order`.  nucleus
counts `hnsw.ef_search` among the rows that pass (recall holds at every
share) and searches a filter's B-tree range exactly, from the vectors in
the index's memory, when it holds up to ~33,000 rows at `ef` 40;
pgvector searches the graph and filters, or uses the B-tree and sorts.

| ann-filtered | nucleus | pgvector | pgvector, iterative_scan off (pgvector) | pgvector, iterative_scan relaxed_order (pgvector) | pgvector, iterative_scan strict_order (pgvector) |
|---|---:|---:|---:|---:|---:|
| index build, s | 60.7 [59.9–61.9] ±2% | 73.7 [72.9–76.7] ±3% | — | — | — |
| filter 50%: recall@10, recall | 0.924 [0.924–0.925] ±0% | — | 0.892 [0.890–0.893] ±0% | 0.892 [0.890–0.893] ±0% | 0.892 [0.890–0.893] ±0% |
| filter 50%: rows returned, rows | 10.0 [10.0–10.0] ±0% | — | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% |
| filter 50%: µs a search, µs | 526 [521–548] ±2% | — | 804 [775–830] ±3% | 843 [824–845] ±1% | 802 [790–850] ±4% |
| filter 10%: recall@10, recall | 0.982 [0.982–0.983] ±0% | — | 0.415 [0.414–0.417] ±0% | 0.933 [0.931–0.933] ±0% | 0.857 [0.857–0.858] ±0% |
| filter 10%: rows returned, rows | 10.0 [10.0–10.0] ±0% | — | 4.16 [4.16–4.18] ±0% | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% |
| filter 10%: µs a search, µs | 1,713 [1,673–1,745] ±2% | — | 809 [805–908] ±7% | 1,821 [1,819–1,830] ±0% | 1,942 [1,917–2,008] ±2% |
| filter 1%: recall@10, recall | 1.00 [1.00–1.00] ±0% | — | 0.045 [0.044–0.046] ±2% | 0.987 [0.987–0.987] ±0% | 0.944 [0.942–0.945] ±0% |
| filter 1%: rows returned, rows | 10.0 [10.0–10.0] ±0% | — | 0.450 [0.444–0.458] ±2% | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% |
| filter 1%: µs a search, µs | 1,087 [1,078–1,130] ±2% | — | 823 [819–832] ±1% | 10,122 [10,046–10,466] ±2% | 10,751 [10,615–10,776] ±1% |
| filter 0.1%: recall@10, recall | 1.00 [1.00–1.00] ±0% | — | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% |
| filter 0.1%: rows returned, rows | 10.0 [10.0–10.0] ±0% | — | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% |
| filter 0.1%: µs a search, µs | 266 [264–271] ±1% | — | 356 [348–356] ±1% | 353 [353–355] ±0% | 354 [352–361] ±1% |
| filter 0.01%: recall@10, recall | 1.00 [1.00–1.00] ±0% | — | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% |
| filter 0.01%: rows returned, rows | 10.0 [10.0–10.0] ±0% | — | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% | 10.0 [10.0–10.0] ±0% |
| filter 0.01%: µs a search, µs | 271 [267–298] ±8% | — | 214 [213–227] ±4% | 217 [211–230] ±4% | 218 [217–218] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T09:30:49+00:00

**OpenAI embeddings** (`bash bench/all.sh ann-dbpedia`):
`text-embedding-3-large`, 99,000 × 1536, cosine (`bench/ann/data.py
dbpedia-openai3-1536-100k`: Qdrant's set), indexed at once, `m` 16,
`ef_construction` 64, 1,000 queries; nucleus in `f32`, `int8` and
`binary` (rescored), pgvector's `vector`, `halfvec` and `bit` re-ranked
(its documented ways to the same codes).  "server µs" is `EXPLAIN
ANALYZE`'s over 200 queries, the query vector taken by a subquery on
pgvector's side (the clients differ: nucleus's Python client sends the
6 KB vector).

| ann-dbpedia | nucleus | pgvector | pgvector (half) | pgvector (binary) |
|---|---:|---:|---:|---:|
| load, s | 3.42 [3.40–3.45] ±1% | 3.55 [3.54–3.84] ±5% | 3.49 [3.48–3.50] ±0% | 3.50 [3.48–3.54] ±1% |
| index build, s | 7.58 [7.57–7.59] ±0% | 55.3 [55.0–55.4] ±0% | 53.6 [53.5–54.1] ±1% | 3.31 [3.23–3.32] ±1% |
| index, resident, MB | 705 [693–726] ±2% | — | — | — |
| index, on disk, MB | 438 [438–438] ±0% | 773 [773–773] ±0% | 386 [386–386] ±0% | 47.0 [47.0–47.0] ±0% |
| ef 10: recall@10, recall | 0.852 [0.852–0.852] ±0% | 0.812 [0.808–0.817] ±1% | 0.812 [0.812–0.814] ±0% | 0.613 [0.611–0.615] ±0% |
| ef 10: µs a search, µs | 557 [556–578] ±2% | 1,121 [1,115–1,144] ±1% | 1,066 [1,055–1,078] ±1% | 279 [274–305] ±6% |
| ef 10: QPS, 10 clients, QPS | 10,572 [9,898–10,633] ±4% | 5,340 [5,000–5,402] ±4% | 5,617 [5,457–5,868] ±4% | 16,549 [15,769–16,754] ±3% |
| ef 20: recall@10, recall | 0.852 [0.852–0.852] ±0% | 0.893 [0.891–0.896] ±0% | 0.892 [0.891–0.895] ±0% | 0.813 [0.812–0.818] ±0% |
| ef 20: µs a search, µs | 502 [490–503] ±1% | 1,577 [1,546–1,583] ±1% | 1,478 [1,432–1,499] ±2% | 450 [441–497] ±6% |
| ef 20: QPS, 10 clients, QPS | 10,974 [10,866–11,041] ±1% | 3,946 [3,896–3,996] ±1% | 4,225 [4,182–4,444] ±3% | 10,629 [10,333–11,103] ±4% |
| ef 40: recall@10, recall | 0.929 [0.929–0.929] ±0% | 0.948 [0.947–0.950] ±0% | 0.948 [0.947–0.948] ±0% | 0.916 [0.914–0.916] ±0% |
| ef 40: µs a search, µs | 611 [602–621] ±2% | 2,359 [2,347–2,414] ±2% | 2,226 [2,218–2,287] ±2% | 777 [757–779] ±2% |
| ef 40: QPS, 10 clients, QPS | 9,516 [9,404–9,836] ±2% | 2,715 [2,668–2,839] ±3% | 3,061 [3,037–3,091] ±1% | 6,750 [6,518–6,998] ±4% |
| ef 80: recall@10, recall | 0.964 [0.964–0.964] ±0% | 0.975 [0.973–0.975] ±0% | 0.974 [0.973–0.974] ±0% | 0.954 [0.953–0.954] ±0% |
| ef 80: µs a search, µs | 757 [754–761] ±0% | 3,883 [3,836–3,909] ±1% | 3,616 [3,612–3,805] ±3% | 1,059 [1,052–1,064] ±1% |
| ef 80: QPS, 10 clients, QPS | 7,638 [7,506–7,643] ±1% | 1,726 [1,713–1,759] ±1% | 1,934 [1,873–1,952] ±2% | 4,758 [4,357–5,008] ±7% |
| ef 200: recall@10, recall | 0.989 [0.989–0.989] ±0% | 0.991 [0.991–0.991] ±0% | 0.991 [0.991–0.992] ±0% | 0.970 [0.969–0.970] ±0% |
| ef 200: µs a search, µs | 1,196 [1,188–1,212] ±1% | 7,869 [7,822–7,932] ±1% | 7,472 [7,447–7,541] ±1% | 1,548 [1,548–1,644] ±4% |
| ef 200: QPS, 10 clients, QPS | 4,614 [4,275–4,866] ±6% | 891 [884–921] ±2% | 987 [960–991] ±2% | 3,218 [3,072–3,496] ±7% |
| ef 40: server µs a search, µs | 500 [494–501] ±1% | 2,603 [2,566–2,693] ±2% | 2,359 [2,300–2,457] ±3% | 839 [829–873] ±3% |
| ef 60: server µs a search, µs | 563 [554–568] ±1% | 3,304 [3,229–3,447] ±3% | 3,244 [3,234–3,286] ±1% | 1,085 [1,010–1,133] ±6% |
| ef 80: server µs a search, µs | 636 [630–638] ±1% | 4,078 [4,015–4,297] ±4% | 3,705 [3,691–3,798] ±2% | 1,128 [1,103–1,177] ±3% |
| ef 120: server µs a search, µs | 784 [779–818] ±3% | — | — | — |
| ef 200: server µs a search, µs | 1,081 [1,072–1,111] ±2% | 8,173 [8,084–8,300] ±1% | 7,631 [7,621–8,022] ±3% | 1,666 [1,655–1,768] ±4% |
| ef 60: recall@10, recall | — | 0.965 [0.965–0.966] ±0% | 0.965 [0.964–0.965] ±0% | 0.944 [0.943–0.944] ±0% |
| ef 60: µs a search, µs | — | 3,175 [3,125–3,196] ±1% | 2,990 [2,933–3,046] ±2% | 971 [970–982] ±1% |
| ef 60: QPS, 10 clients, QPS | — | 2,060 [1,988–2,082] ±2% | 2,287 [2,162–2,342] ±4% | 5,475 [5,358–5,529] ±2% |
| ef 20: server µs a search, µs | — | 1,773 [1,771–1,827] ±2% | 1,585 [1,568–1,679] ±4% | 514 [501–518] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus, pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T09:43:25+00:00

**By a stored row's vector** (`bash bench/all.sh ann-related`;
`bench/ann/related.py`, the same 99,000 rows, `ef_search` 40, both
clients sending an id): "more like this", `ORDER BY v <=> (SELECT v FROM t
WHERE id = $1) LIMIT 10` with the row left out, and each of 1,000 rows'
ten nearest, `FROM t a, LATERAL (SELECT … ORDER BY b.v <=> a.v LIMIT
10)` — nucleus runs the lateral side's searches on its workers, a row
each; PostgreSQL's nested loop runs its inner index scans on one process:

| ann-related | nucleus | nucleus, one thread | pgvector |
|---|---:|---:|---:|
| index build, s | 34.5 [34.3–34.6] ±0% | — | 57.7 [55.2–58.1] ±3% |
| more like (ef 40): recall@10, recall | 0.965 [0.965–0.965] ±0% | — | 0.977 [0.975–0.980] ±0% |
| more like (ef 40): µs a search, µs | 984 [969–987] ±1% | — | 2,334 [2,281–2,401] ±3% |
| more like (ef 40): server µs, µs | 846 [843–869] ±2% | — | 2,551 [2,481–2,620] ±3% |
| lateral, 1000 rows' nearest, ms | 330 [330–330] ±0% | 851 [848–877] ±2% | 2,281 [2,262–2,292] ±1% |
| lateral: recall@10, recall | 0.982 [0.982–0.982] ±0% | 0.982 [0.982–0.982] ±0% | 0.988 [0.987–0.988] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T09:56:28+00:00

The LATERAL took 149 ms in the F1-end run: its searches now get the
threads of cheap index lookups, by their count and not their cost
(issue #31).

**Sparse vectors searched exactly** (`bash bench/all.sh ann-sparse`;
PLAN.md §M14.12 V6b, `bench/ann/sparse.py`): 100,000 SPLADE-like rows — a
vocabulary of 30,522, ~120 terms a document and ~20 a query by a Zipf
law, log-normal weights — as `sparsevec(30522)`; 200 queries, `SELECT id
FROM t ORDER BY v <#> q LIMIT 10`, one client; both read every row on
several workers:

| ann-sparse | nucleus | nucleus, one thread | pgvector |
|---|---:|---:|---:|
| load, s | 5.99 [5.98–6.02] ±0% | — | 1.36 [1.34–1.36] ±1% |
| recall@10, recall | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% | 1.00 [1.00–1.00] ±0% |
| µs a search, µs | 19,691 [19,600–20,114] ±1% | 71,441 [71,391–71,798] ±0% | 20,702 [20,633–20,866] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — pgvector 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T10:03:11+00:00

The storage models behind the index (`bench/ann/`, calls in a process,
PLAN.md §M14.12 V4) are recorded in the plan.

## Statistics

Aggregates, window functions, exact quantiles, sketches, sampling and
drift tests over doubles and integers (`bash bench/all.sh stats`; PLAN.md
§M14.27, `bench/stats/aggs.py`): a table of 10 million rows — `x` on a
large offset (1e9 + a fraction), `y` spread over 30 decades, `id` the
integers, `g` a thousand groups — beside PostgreSQL (its parallel
workers), numpy (one core, the same data in an array: not a table scan)
and, for the tests PostgreSQL has not, scipy and scikit-learn on the same
values; nucleus also with a `work_mem` of 1 GB (64 MB per worker by
default, PostgreSQL's 4 MB):

| stats | nucleus (ms) | postgresql (ms) | numpy (ms) | python (ms) | nucleus, work_mem 1GB (work_mem 1GB) (ms) |
|---|---:|---:|---:|---:|---:|
| sum | 95.9 [95.4–98.0] ±1% | 84.7 [83.2–85.2] ±1% | 1.88 [1.86–1.93] ±1% | — | 95.6 [90.2–103] ±5% |
| avg spread | 98.1 [96.6–99.3] ±1% | 102 [97.2–104] ±3% | — | — | 97.2 [92.5–98.3] ±2% |
| sum 1000 groups | 116 [113–119] ±2% | 171 [170–171] ±0% | — | — | 116 [115–117] ±1% |
| avg 1M groups | 1,391 [1,354–1,486] ±4% | 1,628 [1,591–1,648] ±1% | — | — | 1,521 [1,368–1,630] ±7% |
| variance | 99.0 [97.5–99.8] ±1% | 92.6 [91.2–93.0] ±1% | 7.19 [7.11–8.59] ±9% | — | 99.3 [97.6–101] ±1% |
| stddev 1000 groups | 126 [124–131] ±2% | 181 [180–182] ±0% | — | — | 126 [125–128] ±1% |
| variance of integers | 86.3 [84.6–87.1] ±1% | 147 [144–148] ±1% | — | — | 87.1 [85.0–87.9] ±2% |
| skewness, kurtosis | 178 [175–179] ±1% | — | — | — | 175 [172–188] ±4% |
| corr | 121 [120–123] ±1% | 99.7 [99.1–101] ±1% | 35.1 [34.8–36.4] ±2% | — | 120 [119–121] ±1% |
| regression 1000 groups | 183 [176–190] ±3% | 196 [195–197] ±0% | — | — | 178 [177–186] ±2% |
| row_number by groups | 2,125 [2,104–2,141] ±1% | 4,556 [4,546–4,578] ±0% | — | — | 1,876 [1,854–1,889] ±1% |
| top 3 by groups | 1,985 [1,975–2,012] ±1% | 3,693 [3,668–3,734] ±1% | — | — | 1,733 [1,723–1,748] ±1% |
| running sum | 3,356 [3,338–3,375] ±0% | 2,302 [2,296–2,320] ±0% | — | — | 3,395 [3,375–3,401] ±0% |
| moving avg 10 rows | 4,334 [4,326–4,402] ±1% | 8,598 [8,568–8,616] ±0% | — | — | 4,385 [4,367–4,417] ±0% |
| lag | 1,844 [1,832–1,879] ±1% | 2,150 [2,139–2,163] ±0% | — | — | 1,855 [1,845–1,912] ±1% |
| median | 531 [529–536] ±1% | 1,932 [1,928–1,938] ±0% | 25.3 [25.2–25.8] ±1% | — | 161 [160–163] ±1% |
| p50, p95, p99 | 545 [542–558] ±1% | 2,181 [2,147–2,191] ±1% | — | — | 171 [168–172] ±1% |
| percentile_disc | 508 [505–511] ±1% | 2,034 [2,017–2,036] ±0% | 43.4 [43.3–43.6] ±0% | — | 159 [157–160] ±1% |
| median 1000 groups | 520 [518–529] ±1% | 459 [446–463] ±2% | — | — | 187 [187–198] ±2% |
| mode | 610 [609–616] ±1% | 1,085 [1,075–1,088] ±1% | — | — | 187 [184–194] ±2% |
| histogram | 89.6 [88.8–90.5] ±1% | — | — | — | 91.7 [88.7–95.5] ±3% |
| count distinct | 75.0 [74.0–77.7] ±2% | 399 [389–407] ±2% | — | — | 76.6 [73.3–77.5] ±2% |
| approx_count_distinct | 87.8 [87.0–90.0] ±1% | — | — | — | 88.6 [85.9–89.5] ±2% |
| approx_count_distinct 1000 groups | 272 [271–274] ±0% | — | — | — | 275 [275–278] ±1% |
| count distinct 1000 groups | 94.6 [93.9–95.5] ±1% | 767 [744–803] ±3% | — | — | 95.6 [93.3–98.1] ±2% |
| approx_percentile | 97.5 [96.5–98.4] ±1% | — | — | — | 98.5 [98.1–105] ±3% |
| approx_top_k | 162 [161–166] ±1% | — | — | — | 165 [162–167] ±1% |
| tablesample | 108 [105–109] ±1% | 191 [188–193] ±1% | — | — | 106 [105–127] ±8% |
| tablesample repeatable | 141 [139–143] ±1% | 189 [188–189] ±0% | — | — | 144 [143–147] ±1% |
| hash_unit split | 265 [263–269] ±1% | — | — | — | 267 [265–272] ±1% |
| reservoir_sample | 93.2 [92.8–93.6] ±0% | — | — | — | 93.5 [91.6–97.1] ±2% |
| order by random() limit | 143 [141–145] ±1% | 604 [602–607] ±0% | — | — | 146 [140–154] ±4% |
| ks_test | 658 [656–669] ±1% | — | — | 392 [389–392] ±0% | 233 [231–234] ±1% |
| auc | 736 [731–742] ±1% | — | — | 1,278 [1,267–1,283] ±0% | 325 [320–328] ±1% |
| psi | 659 [654–666] ±1% | — | — | — | 238 [236–239] ±1% |
| chisq_test | 173 [167–184] ±4% | — | — | — | 171 [170–176] ±2% |
| js_divergence | 174 [169–177] ±2% | — | — | — | 172 [170–175] ±1% |
| summarize | 419 [417–425] ±1% | — | — | — | 416 [414–418] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew), python scipy 1.18.1, scikit-learn 1.9.1 — nucleus 9842ac249+changes — 2026-12-05T10:12:51+00:00

What the times do not show: nucleus gives the same bits every run, the
exact value rounded once — the variance of `x`, `corr(x, id)` and the
running sums are exact where PostgreSQL's double accumulators differ from
run to run past the ninth digit and lose the fractions past 10¹⁶; the
quantiles are PostgreSQL's and numpy's bit for bit; the sketches' bytes
are the same in every executor and run; a `REPEATABLE` sample is the
same rows on every machine and in row and column storage (PostgreSQL's
depends on the pages).  Ordered by `id` a window sorts nothing: a
table's scan gives the primary key's order.  Against the native, tuned
PostgreSQL a few plain aggregates are behind (`sum` 1.13× its time,
`variance` 1.07×, `corr` 1.21×): its parallel workers read 8 GB of
buffers; PLAN.md §M14.27's notes keep the comparison with PostgreSQL in
Docker.  The running sum is behind too, 1.46× (0.86× in the F1-end run):
each row's read of the exact sum copies and folds its bins (issue #32).

## Text analysis

**Analyzers and text queries** (`bash bench/all.sh analyzers`; PLAN.md
§M14.21 T1, T2, T4, T5, `bench/text/analyzers.py`): BEIR FiQA's 57,638
documents (title and text, 44 MB) in a table; each analyzer's terms
counted over every document through SQL — `sum(cardinality(tokenize(body,
a)))` — against PostgreSQL's `to_tsvector` (which counts distinct terms
a document); text queries without an index — `count(*) WHERE body @@ q`
against `to_tsvector('simple', body) @@ q::tsquery` — and with one,
`CREATE INDEX … USING text (body)` against a GIN on `to_tsvector('simple',
body)`; both also on one thread:

| analyzers | nucleus (ms) | nucleus, one thread (ms) | postgresql (ms) | postgresql, one thread (postgresql) (ms) |
|---|---:|---:|---:|---:|
| analyzer simple | 171 [167–172] ±1% | 1,009 [1,003–1,012] ±0% | 933 [932–935] ±0% | 2,695 [2,691–2,703] ±0% |
| analyzer porter | 291 [285–296] ±2% | 1,917 [1,901–1,952] ±1% | — | — |
| analyzer english | 296 [292–299] ±1% | 1,993 [1,972–1,994] ±0% | 1,157 [1,155–1,158] ±0% | 3,335 [3,327–3,341] ±0% |
| analyzer hungarian | 290 [289–304] ±2% | 1,908 [1,901–1,915] ±0% | 1,352 [1,350–1,358] ±0% | 3,900 [3,891–3,912] ±0% |
| analyzer trigram | 405 [397–413] ±2% | 2,458 [2,455–2,461] ±0% | — | — |
| @@ market, no index | 120 [116–128] ±4% | 738 [736–739] ±0% | 936 [935–937] ±0% | 2,692 [2,688–2,700] ±0% |
| @@ stock market, no index | 119 [117–129] ±4% | 748 [746–754] ±0% | 937 [935–937] ±0% | 2,690 [2,685–2,700] ±0% |
| @@ stock AND market, no index | 119 [118–124] ±2% | 753 [748–755] ±0% | 937 [935–939] ±0% | 2,687 [2,681–2,699] ±0% |
| @@ "stock market", no index | 121 [118–123] ±2% | 752 [750–753] ±0% | 937 [936–941] ±0% | 2,694 [2,688–2,703] ±0% |
| @@ invest*, no index | 119 [115–121] ±2% | 740 [738–741] ±0% | 935 [933–936] ±0% | 2,697 [2,691–2,704] ±0% |
| @@ markte~1, no index | 132 [130–138] ±3% | 846 [844–848] ±0% | — | — |
| CREATE INDEX | 531 [491–579] ±7% | — | 1,641 [1,637–1,651] ±1% | — |
| @@ market, indexed | 0.528 [0.495–0.554] ±4% | — | 3.95 [3.80–4.14] ±8% | — |
| @@ stock market, indexed | 0.717 [0.699–0.761] ±3% | — | 3.70 [3.64–3.77] ±8% | — |
| @@ stock AND market, indexed | 0.310 [0.280–0.325] ±5% | — | 0.914 [0.901–0.921] ±8% | — |
| @@ "stock market", indexed | 0.671 [0.652–0.695] ±2% | — | 232 [231–232] ±0% | — |
| @@ invest*, indexed | 0.952 [0.931–0.967] ±2% | — | 4.30 [4.21–4.35] ±3% | — |
| @@ markte~1, indexed | 3.92 [3.88–3.93] ±1% | — | — | — |
| @@ market, rows read, indexed | 7.75 [7.60–8.51] ±5% | — | 10.3 [10.1–10.4] ±2% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T10:49:33+00:00

### BM25 ranking

`bench/text/beir.py` (PLAN.md §M14.21 T5, T5b, T5c, T6): BEIR's SciFact,
NFCorpus, ArguAna and FiQA (title and text), a text index, and each
judged test query — its query-syntax characters taken out, a bag of
words — as `SELECT id FROM docs WHERE body @@ q ORDER BY score(body @@ q)
DESC, id LIMIT 11`; nDCG@10 as Anserini's trec_eval computes it (every
judged query; ArguAna's query document left out); the mean and median ms
of a query through the protocol.  Against ParadeDB's `pg_search` 0.27.1
(Tantivy's BM25 in PostgreSQL 18, in Docker on the same machine; `body
||| q ORDER BY pdb.score(id) DESC LIMIT 11`, timed by `\timing` inside
the container) — both with Snowball's English stemmer and stop words
(`english`), k1 1.2, b 0.75 (`bash bench/all.sh bm25`):

| bm25 | nucleus | paradedb |
|---|---:|---:|
| scifact: nDCG@10, nDCG@10 | 0.689 [0.689–0.689] ±0% | 0.684 [0.684–0.684] ±0% |
| scifact: CREATE INDEX, ms | 115 [114–126] ±4% | 270 [265–296] ±5% |
| scifact: mean, ms | 0.172 [0.168–0.181] ±3% | 0.844 [0.842–0.871] ±1% |
| scifact: p50, ms | 0.167 [0.163–0.175] ±3% | 0.810 [0.803–0.837] ±2% |
| nfcorpus: nDCG@10, nDCG@10 | 0.329 [0.329–0.329] ±0% | 0.322 [0.322–0.322] ±0% |
| nfcorpus: CREATE INDEX, ms | 97.5 [97.0–106] ±4% | 198 [196–208] ±3% |
| nfcorpus: mean, ms | 0.122 [0.121–0.132] ±4% | 0.418 [0.414–0.423] ±1% |
| nfcorpus: p50, ms | 0.125 [0.124–0.130] ±2% | 0.388 [0.385–0.395] ±1% |
| arguana: nDCG@10, nDCG@10 | 0.496 [0.496–0.496] ±0% | 0.482 [0.482–0.482] ±0% |
| arguana: CREATE INDEX, ms | 151 [148–173] ±6% | 315 [308–323] ±2% |
| arguana: mean, ms | 2.21 [2.18–2.24] ±1% | 5.78 [5.76–5.79] ±0% |
| arguana: p50, ms | 0.800 [0.791–0.802] ±1% | 5.25 [5.23–5.25] ±0% |
| fiqa: nDCG@10, nDCG@10 | 0.253 [0.253–0.253] ±0% | 0.250 [0.250–0.250] ±0% |
| fiqa: CREATE INDEX, ms | 554 [542–567] ±2% | 381 [375–403] ±3% |
| fiqa: mean, ms | 0.360 [0.347–0.366] ±2% | 1.73 [1.72–1.74] ±0% |
| fiqa: p50, ms | 0.330 [0.319–0.338] ±2% | 1.69 [1.68–1.70] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — paradedb pg_search 0.27.1 — nucleus 9842ac249+changes — 2026-12-05T11:11:25+00:00

With a second condition (`bash bench/all.sh bm25-filters`; PLAN.md
§M14.21 T5a, T5b: `AND n % 100 < p`, `n` a row's number): the index
reads its matches best first until 10 pass, against the same order by
`score(…) + 0`, which the index does not rank by (every match read — by a
merge with the table's scan — and scored on its text) — the same rows:

| bm25-filters | nucleus | nucleus, ranked by the index | nucleus, every match scored |
|---|---:|---:|---:|
| scifact: nDCG@10, nDCG@10 | 0.689 [0.689–0.689] ±0% | — | — |
| scifact: CREATE INDEX, ms | 117 [114–118] ±2% | — | — |
| scifact: mean, ms | 0.171 [0.170–0.175] ±1% | — | — |
| scifact: p50, ms | 0.168 [0.167–0.170] ±1% | — | — |
| scifact: filter 50%, mean, ms | — | 0.207 [0.206–0.212] ±2% | 80.5 [79.8–80.6] ±1% |
| scifact: filter 50%, p50, ms | — | 0.199 [0.198–0.203] ±1% | 83.4 [83.3–83.7] ±0% |
| scifact: filter 10%, mean, ms | — | 0.418 [0.416–0.426] ±1% | 17.2 [17.0–17.3] ±1% |
| scifact: filter 10%, p50, ms | — | 0.406 [0.406–0.413] ±1% | 17.9 [17.6–17.9] ±1% |
| scifact: filter 1%, mean, ms | — | 2.00 [2.00–2.02] ±0% | 3.56 [3.52–3.59] ±1% |
| scifact: filter 1%, p50, ms | — | 1.98 [1.98–1.99] ±0% | 3.65 [3.64–3.70] ±1% |
| nfcorpus: nDCG@10, nDCG@10 | 0.329 [0.329–0.329] ±0% | — | — |
| nfcorpus: CREATE INDEX, ms | 98.2 [97.9–98.3] ±0% | — | — |
| nfcorpus: mean, ms | 0.121 [0.120–0.129] ±4% | — | — |
| nfcorpus: p50, ms | 0.125 [0.124–0.128] ±2% | — | — |
| nfcorpus: filter 50%, mean, ms | — | 0.141 [0.141–0.154] ±5% | 16.9 [16.8–17.0] ±1% |
| nfcorpus: filter 50%, p50, ms | — | 0.145 [0.143–0.152] ±3% | 7.11 [6.92–7.12] ±2% |
| nfcorpus: filter 10%, mean, ms | — | 0.276 [0.272–0.277] ±1% | 4.34 [4.30–4.35] ±1% |
| nfcorpus: filter 10%, p50, ms | — | 0.294 [0.289–0.297] ±1% | 2.12 [2.12–2.15] ±1% |
| nfcorpus: filter 1%, mean, ms | — | 0.845 [0.839–0.856] ±1% | 1.12 [1.12–1.12] ±0% |
| nfcorpus: filter 1%, p50, ms | — | 0.543 [0.538–0.553] ±1% | 0.652 [0.648–0.662] ±1% |
| arguana: nDCG@10, nDCG@10 | 0.496 [0.496–0.496] ±0% | — | — |
| arguana: CREATE INDEX, ms | 153 [152–155] ±1% | — | — |
| arguana: mean, ms | 2.22 [2.21–2.22] ±0% | — | — |
| arguana: p50, ms | 0.796 [0.793–0.799] ±0% | — | — |
| arguana: filter 50%, mean, ms | — | 2.26 [2.25–2.27] ±1% | 216 [216–216] ±0% |
| arguana: filter 50%, p50, ms | — | 0.834 [0.830–0.843] ±1% | 214 [214–214] ±0% |
| arguana: filter 10%, mean, ms | — | 2.45 [2.43–2.45] ±1% | 48.8 [48.8–48.8] ±0% |
| arguana: filter 10%, p50, ms | — | 1.03 [1.03–1.04] ±1% | 48.4 [48.4–48.5] ±0% |
| arguana: filter 1%, mean, ms | — | 4.30 [4.30–4.33] ±0% | 8.27 [8.26–8.28] ±0% |
| arguana: filter 1%, p50, ms | — | 2.96 [2.96–2.98] ±0% | 8.23 [8.20–8.24] ±0% |
| fiqa: nDCG@10, nDCG@10 | 0.253 [0.253–0.253] ±0% | — | — |
| fiqa: CREATE INDEX, ms | 565 [544–568] ±2% | — | — |
| fiqa: mean, ms | 0.347 [0.344–0.431] ±13% ⚠ | — | — |
| fiqa: p50, ms | 0.321 [0.318–0.327] ±2% | — | — |
| fiqa: filter 50%, mean, ms | — | 0.471 [0.459–0.473] ±2% | 408 [408–410] ±0% |
| fiqa: filter 50%, p50, ms | — | 0.438 [0.428–0.439] ±1% | 404 [404–406] ±0% |
| fiqa: filter 10%, mean, ms | — | 0.669 [0.654–0.676] ±2% | 87.6 [87.5–87.6] ±0% |
| fiqa: filter 10%, p50, ms | — | 0.602 [0.590–0.611] ±2% | 86.7 [86.3–87.1] ±0% |
| fiqa: filter 1%, mean, ms | — | 2.80 [2.75–2.83] ±1% | 14.5 [14.4–14.5] ±0% |
| fiqa: filter 1%, p50, ms | — | 2.76 [2.72–2.80] ±1% | 14.1 [13.9–14.1] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T11:14:13+00:00

Ranked by the index, a query costs about what it does unfiltered while
half or a tenth of the rows pass; at one in a hundred the index reads
further down its list before ten pass, and is still the faster:
1.8–5.2× where queries match many documents, 1.3× on NFCorpus, whose
queries match few.

With each row's snippet (`bash bench/all.sh bm25-snippets`; PLAN.md
§M14.21 T6: `SELECT id, snippet(body @@ q) … LIMIT 11`, 35 words;
ParadeDB `pdb.snippet(body)`, Tantivy's 150 characters):

| bm25-snippets | nucleus | nucleus, snippets | paradedb, snippets (paradedb) |
|---|---:|---:|---:|
| scifact: nDCG@10, nDCG@10 | 0.689 [0.689–0.689] ±0% | — | 0.684 [0.684–0.684] ±0% |
| scifact: CREATE INDEX, ms | 116 [115–118] ±2% | — | 268 [266–278] ±2% |
| scifact: mean, ms | 0.171 [0.171–0.173] ±1% | 1.08 [1.07–1.09] ±1% | 1.45 [1.44–1.46] ±1% |
| scifact: p50, ms | 0.167 [0.165–0.169] ±1% | 1.04 [1.03–1.05] ±1% | 1.39 [1.38–1.41] ±1% |
| nfcorpus: nDCG@10, nDCG@10 | 0.329 [0.329–0.329] ±0% | — | 0.322 [0.322–0.322] ±0% |
| nfcorpus: CREATE INDEX, ms | 101 [97.5–114] ±7% | — | 199 [196–224] ±6% |
| nfcorpus: mean, ms | 0.120 [0.119–0.122] ±1% | 0.868 [0.851–0.872] ±1% | 0.903 [0.883–0.965] ±4% |
| nfcorpus: p50, ms | 0.125 [0.124–0.126] ±1% | 0.974 [0.955–0.974] ±1% | 0.959 [0.928–1.00] ±3% |
| arguana: nDCG@10, nDCG@10 | 0.496 [0.496–0.496] ±0% | — | 0.482 [0.482–0.482] ±0% |
| arguana: CREATE INDEX, ms | 152 [149–154] ±1% | — | 311 [307–327] ±3% |
| arguana: mean, ms | 2.20 [2.18–2.21] ±1% | 3.07 [3.05–3.09] ±0% | 7.55 [7.53–7.59] ±0% |
| arguana: p50, ms | 0.792 [0.789–0.795] ±0% | 1.66 [1.65–1.66] ±0% | 6.86 [6.85–6.88] ±0% |
| fiqa: nDCG@10, nDCG@10 | 0.253 [0.253–0.253] ±0% | — | 0.250 [0.250–0.250] ±0% |
| fiqa: CREATE INDEX, ms | 557 [549–562] ±1% | — | 366 [364–371] ±1% |
| fiqa: mean, ms | 0.339 [0.339–0.352] ±2% | 0.945 [0.944–0.959] ±1% | 2.23 [2.21–2.24] ±0% |
| fiqa: p50, ms | 0.316 [0.314–0.327] ±2% | 0.910 [0.907–0.911] ±0% | 2.17 [2.15–2.17] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — paradedb pg_search 0.27.1 — nucleus 9842ac249+changes — 2026-12-05T12:31:34+00:00

**MS MARCO passage** (`bash bench/all.sh msmarco`; PLAN.md §M14.21 T5b,
T5c): 8,841,823 passages, BEIR's dev split, its first 1,000 queries,
`english`, k1 1.2, b 0.75 — the same query, the same nDCG@10 measure;
the server's index cache a quarter of the machine's memory by default;
with 50, 10 and 1 % filters (a 1 % filter's time is its rows: about
1,100 found rows read a lookup each before 11 pass):

| msmarco | nucleus | nucleus, ranked by the index | paradedb |
|---|---:|---:|---:|
| msmarco: nDCG@10, nDCG@10 | 0.260 [0.260–0.260] ±0% | — | 0.258 [0.258–0.258] ±0% |
| msmarco: CREATE INDEX, ms | 36,417 [36,227–36,766] ±1% | — | 142,325 [141,564–142,489] ±0% |
| msmarco: mean, ms | 1.87 [1.86–1.89] ±1% | — | 6.80 [6.79–6.82] ±0% |
| msmarco: p50, ms | 1.27 [1.26–1.27] ±0% | — | 7.24 [7.24–7.32] ±1% |
| msmarco: filter 50%, mean, ms | — | 3.02 [2.98–3.07] ±2% | — |
| msmarco: filter 50%, p50, ms | — | 2.38 [2.38–2.44] ±2% | — |
| msmarco: filter 10%, mean, ms | — | 4.42 [4.34–4.65] ±4% | — |
| msmarco: filter 10%, p50, ms | — | 3.43 [3.39–3.62] ±4% | — |
| msmarco: filter 1%, mean, ms | — | 15.6 [15.5–15.7] ±0% | — |
| msmarco: filter 1%, p50, ms | — | 14.9 [14.8–15.0] ±1% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — paradedb pg_search 0.27.1 — nucleus 9842ac249+changes — 2026-12-05T12:36:00+00:00

ParadeDB here with `shared_buffers` 1 GB, `maintenance_work_mem` 512 MB
and two build workers: with its image's settings (2.4 GB, five workers
of 620 MB) the index build outgrew Docker's 4 GB VM and a backend was
killed, twice.  The 1 % filter's time has spread between runs (15.5–15.7 ms
here, 16–24 in the F1-end whole run, 26–37 in the one before): its
~1,100 lookups a query go where the rows are, so it follows what the
machine's memory holds at the time.

### Hybrid search

`bench/text/hybrid.py` (PLAN.md §M14.21 T7a; `bash bench/all.sh
hybrid`): the same corpora and queries with BAAI/bge-small-en-v1.5's
vectors (`bench/text/embed.py`, fastembed, 384 dimensions) in a
`vector(384)` column with an HNSW index (cosine, pgvector's defaults)
beside the text index (`english`, 1.2 / 0.75): BM25 alone, the vectors
alone, `ORDER BY rrf(score(body @@ q), emb <=> $1) DESC, id LIMIT 11` and
`convex(…, 0.5)`; ParadeDB 0.27.1 with pgvector 0.8.6 the same, its RRF
as its documentation writes it (a CTE a ranking's first 100, `RANK()`, a
`FULL OUTER JOIN`; `hnsw.ef_search` 100):

| hybrid | nucleus | paradedb |
|---|---:|---:|
| scifact text: nDCG@10, nDCG@10 | 0.689 [0.689–0.689] ±0% | 0.684 [0.684–0.684] ±0% |
| scifact text: mean, ms | 0.249 [0.231–0.257] ±4% | 0.852 [0.842–0.872] ±1% |
| scifact text: p50, ms | 0.244 [0.228–0.252] ±4% | 0.819 [0.809–0.838] ±1% |
| scifact vector: nDCG@10, nDCG@10 | 0.713 [0.713–0.713] ±0% | 0.716 [0.716–0.716] ±0% |
| scifact vector: mean, ms | 0.270 [0.232–0.280] ±7% | 0.420 [0.387–0.424] ±4% |
| scifact vector: p50, ms | 0.271 [0.232–0.278] ±7% | 0.417 [0.385–0.424] ±4% |
| scifact rrf: nDCG@10, nDCG@10 | 0.733 [0.733–0.733] ±0% | 0.733 [0.733–0.733] ±0% |
| scifact rrf: mean, ms | 1.28 [1.25–1.36] ±3% | 7.06 [6.96–7.44] ±3% |
| scifact rrf: p50, ms | 1.26 [1.24–1.35] ±3% | 7.01 [6.86–7.28] ±2% |
| scifact convex: nDCG@10, nDCG@10 | 0.744 [0.744–0.744] ±0% | — |
| scifact convex: mean, ms | 1.44 [1.42–1.65] ±7% | — |
| scifact convex: p50, ms | 1.44 [1.41–1.59] ±5% | — |
| nfcorpus text: nDCG@10, nDCG@10 | 0.329 [0.329–0.329] ±0% | 0.322 [0.322–0.322] ±0% |
| nfcorpus text: mean, ms | 0.167 [0.164–0.182] ±4% | 0.428 [0.423–0.500] ±7% |
| nfcorpus text: p50, ms | 0.169 [0.167–0.181] ±3% | 0.401 [0.397–0.469] ±7% |
| nfcorpus vector: nDCG@10, nDCG@10 | 0.316 [0.316–0.316] ±0% | 0.330 [0.330–0.332] ±0% |
| nfcorpus vector: mean, ms | 0.212 [0.205–0.230] ±5% | 0.388 [0.378–0.394] ±2% |
| nfcorpus vector: p50, ms | 0.207 [0.205–0.227] ±5% | 0.389 [0.376–0.393] ±2% |
| nfcorpus rrf: nDCG@10, nDCG@10 | 0.360 [0.360–0.360] ±0% | 0.363 [0.363–0.363] ±0% |
| nfcorpus rrf: mean, ms | 1.11 [1.09–1.12] ±1% | 4.81 [4.74–5.03] ±2% |
| nfcorpus rrf: p50, ms | 1.14 [1.13–1.15] ±1% | 4.74 [4.66–5.00] ±3% |
| nfcorpus convex: nDCG@10, nDCG@10 | 0.363 [0.363–0.363] ±0% | — |
| nfcorpus convex: mean, ms | 1.24 [1.22–1.30] ±3% | — |
| nfcorpus convex: p50, ms | 1.31 [1.30–1.32] ±1% | — |
| arguana text: nDCG@10, nDCG@10 | 0.496 [0.496–0.496] ±0% | 0.482 [0.482–0.482] ±0% |
| arguana text: mean, ms | 2.28 [2.27–2.29] ±0% | 5.77 [5.75–5.78] ±0% |
| arguana text: p50, ms | 0.858 [0.848–0.869] ±1% | 5.23 [5.23–5.25] ±0% |
| arguana vector: nDCG@10, nDCG@10 | 0.597 [0.597–0.597] ±0% | 0.595 [0.595–0.595] ±0% |
| arguana vector: mean, ms | 0.216 [0.210–0.226] ±3% | 0.367 [0.347–0.376] ±3% |
| arguana vector: p50, ms | 0.214 [0.209–0.220] ±2% | 0.361 [0.345–0.371] ±3% |
| arguana rrf: nDCG@10, nDCG@10 | 0.598 [0.598–0.598] ±0% | 0.589 [0.589–0.589] ±0% |
| arguana rrf: mean, ms | 3.33 [3.32–3.36] ±0% | 6.83 [6.77–6.93] ±1% |
| arguana rrf: p50, ms | 1.94 [1.93–1.96] ±1% | 6.32 [6.26–6.34] ±0% |
| arguana convex: nDCG@10, nDCG@10 | 0.617 [0.617–0.617] ±0% | — |
| arguana convex: mean, ms | 3.50 [3.49–3.58] ±1% | — |
| arguana convex: p50, ms | 2.11 [2.09–2.16] ±1% | — |
| fiqa text: nDCG@10, nDCG@10 | 0.253 [0.253–0.253] ±0% | 0.250 [0.250–0.250] ±0% |
| fiqa text: mean, ms | 0.391 [0.382–0.409] ±3% | 1.73 [1.69–1.75] ±1% |
| fiqa text: p50, ms | 0.366 [0.356–0.380] ±3% | 1.68 [1.66–1.71] ±1% |
| fiqa vector: nDCG@10, nDCG@10 | 0.367 [0.367–0.367] ±0% | 0.373 [0.372–0.373] ±0% |
| fiqa vector: mean, ms | 0.343 [0.337–0.348] ±1% | 0.638 [0.618–0.663] ±3% |
| fiqa vector: p50, ms | 0.340 [0.334–0.343] ±1% | 0.628 [0.610–0.641] ±2% |
| fiqa rrf: nDCG@10, nDCG@10 | 0.357 [0.357–0.357] ±0% | 0.359 [0.358–0.359] ±0% |
| fiqa rrf: mean, ms | 1.94 [1.92–1.97] ±1% | 3.47 [3.37–3.53] ±2% |
| fiqa rrf: p50, ms | 1.90 [1.90–1.93] ±1% | 3.44 [3.32–3.46] ±2% |
| fiqa convex: nDCG@10, nDCG@10 | 0.383 [0.383–0.383] ±0% | — |
| fiqa convex: mean, ms | 2.13 [2.07–2.15] ±2% | — |
| fiqa convex: p50, ms | 2.09 [2.05–2.10] ±1% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — paradedb pg_search 0.27.1, pgvector 0.8.6 — nucleus 9842ac249+changes — 2026-12-05T12:54:10+00:00

With learned sparse vectors (`bash bench/all.sh hybrid-sparse`; PLAN.md
§M14.21 T7b): SPLADE++ (`prithivida/Splade_PP_en_v1`) in a
`sparsevec(30522)` column, nucleus's `USING sparse` index (exact) against
pgvector's HNSW on `sparsevec_ip_ops` (`ef_search` 40); `ORDER BY sv <#>
$1, id LIMIT 11`, and nucleus's `rrf` of all three rankings:

| hybrid-sparse | nucleus | paradedb |
|---|---:|---:|
| scifact: sparse index, ms | 74.2 [72.2–75.9] ±2% | — |
| scifact text: nDCG@10, nDCG@10 | 0.689 [0.689–0.689] ±0% | 0.684 [0.684–0.684] ±0% |
| scifact text: mean, ms | 0.274 [0.272–0.278] ±1% | 0.859 [0.850–0.876] ±6% |
| scifact text: p50, ms | 0.269 [0.267–0.271] ±1% | 0.829 [0.817–0.843] ±5% |
| scifact vector: nDCG@10, nDCG@10 | 0.713 [0.713–0.713] ±0% | 0.719 [0.719–0.719] ±0% |
| scifact vector: mean, ms | 0.269 [0.264–0.272] ±1% | 0.397 [0.393–0.429] ±9% |
| scifact vector: p50, ms | 0.270 [0.264–0.271] ±1% | 0.396 [0.391–0.424] ±8% |
| scifact rrf: nDCG@10, nDCG@10 | 0.733 [0.733–0.733] ±0% | 0.733 [0.733–0.733] ±0% |
| scifact rrf: mean, ms | 1.29 [1.27–1.39] ±4% | 7.94 [7.79–8.36] ±6% |
| scifact rrf: p50, ms | 1.28 [1.26–1.33] ±2% | 7.72 [7.66–8.22] ±7% |
| scifact convex: nDCG@10, nDCG@10 | 0.744 [0.744–0.744] ±0% | — |
| scifact convex: mean, ms | 1.45 [1.42–1.63] ±6% | — |
| scifact convex: p50, ms | 1.45 [1.42–1.47] ±1% | — |
| scifact splade: nDCG@10, nDCG@10 | 0.709 [0.709–0.709] ±0% | 0.699 [0.698–0.700] ±0% |
| scifact splade: mean, ms | 1.07 [1.07–1.09] ±1% | 0.796 [0.781–0.835] ±5% |
| scifact splade: p50, ms | 1.03 [1.03–1.06] ±1% | 0.782 [0.771–0.819] ±5% |
| scifact rrf3: nDCG@10, nDCG@10 | 0.737 [0.737–0.737] ±0% | — |
| scifact rrf3: mean, ms | 2.70 [2.66–2.72] ±1% | — |
| scifact rrf3: p50, ms | 2.64 [2.60–2.67] ±1% | — |
| nfcorpus: sparse index, ms | 49.5 [49.0–50.9] ±1% | — |
| nfcorpus text: nDCG@10, nDCG@10 | 0.329 [0.329–0.329] ±0% | 0.322 [0.322–0.322] ±0% |
| nfcorpus text: mean, ms | 0.176 [0.175–0.189] ±3% | 0.437 [0.432–0.463] ±6% |
| nfcorpus text: p50, ms | 0.183 [0.180–0.190] ±2% | 0.414 [0.405–0.444] ±7% |
| nfcorpus vector: nDCG@10, nDCG@10 | 0.316 [0.316–0.316] ±0% | 0.330 [0.330–0.332] ±0% |
| nfcorpus vector: mean, ms | 0.213 [0.208–0.227] ±4% | 0.378 [0.376–0.389] ±6% |
| nfcorpus vector: p50, ms | 0.211 [0.205–0.217] ±2% | 0.376 [0.373–0.385] ±6% |
| nfcorpus rrf: nDCG@10, nDCG@10 | 0.360 [0.360–0.360] ±0% | 0.363 [0.363–0.363] ±0% |
| nfcorpus rrf: mean, ms | 1.10 [1.09–1.18] ±3% | 5.35 [5.27–5.95] ±9% |
| nfcorpus rrf: p50, ms | 1.15 [1.14–1.17] ±1% | 5.22 [5.17–5.82] ±9% |
| nfcorpus convex: nDCG@10, nDCG@10 | 0.363 [0.363–0.363] ±0% | — |
| nfcorpus convex: mean, ms | 1.25 [1.22–1.26] ±2% | — |
| nfcorpus convex: p50, ms | 1.31 [1.29–1.33] ±1% | — |
| nfcorpus splade: nDCG@10, nDCG@10 | 0.343 [0.343–0.343] ±0% | 0.323 [0.322–0.323] ±0% |
| nfcorpus splade: mean, ms | 0.363 [0.359–0.368] ±1% | 0.532 [0.527–0.569] ±7% |
| nfcorpus splade: p50, ms | 0.323 [0.322–0.328] ±1% | 0.524 [0.520–0.559] ±7% |
| nfcorpus rrf3: nDCG@10, nDCG@10 | 0.359 [0.359–0.359] ±0% | — |
| nfcorpus rrf3: mean, ms | 1.73 [1.72–1.77] ±1% | — |
| nfcorpus rrf3: p50, ms | 1.73 [1.73–1.78] ±1% | — |
| arguana: sparse index, ms | 123 [122–125] ±1% | — |
| arguana text: nDCG@10, nDCG@10 | 0.496 [0.496–0.496] ±0% | 0.482 [0.482–0.482] ±0% |
| arguana text: mean, ms | 2.28 [2.26–2.30] ±1% | 5.80 [5.77–6.01] ±3% |
| arguana text: p50, ms | 0.854 [0.852–0.873] ±1% | 5.25 [5.24–5.44] ±3% |
| arguana vector: nDCG@10, nDCG@10 | 0.597 [0.597–0.597] ±0% | 0.595 [0.595–0.595] ±0% |
| arguana vector: mean, ms | 0.221 [0.215–0.224] ±2% | 0.354 [0.352–0.378] ±5% |
| arguana vector: p50, ms | 0.218 [0.214–0.219] ±1% | 0.351 [0.348–0.375] ±5% |
| arguana rrf: nDCG@10, nDCG@10 | 0.598 [0.598–0.598] ±0% | 0.589 [0.589–0.589] ±0% |
| arguana rrf: mean, ms | 3.38 [3.35–3.42] ±1% | 6.86 [6.81–7.11] ±3% |
| arguana rrf: p50, ms | 1.99 [1.97–1.99] ±1% | 6.32 [6.28–6.47] ±3% |
| arguana convex: nDCG@10, nDCG@10 | 0.617 [0.617–0.617] ±0% | — |
| arguana convex: mean, ms | 3.54 [3.53–3.58] ±1% | — |
| arguana convex: p50, ms | 2.14 [2.13–2.18] ±1% | — |
| arguana splade: nDCG@10, nDCG@10 | 0.474 [0.474–0.474] ±0% | 0.473 [0.472–0.473] ±0% |
| arguana splade: mean, ms | 3.86 [3.85–4.00] ±2% | 1.37 [1.37–1.40] ±3% |
| arguana splade: p50, ms | 3.86 [3.86–4.01] ±2% | 1.36 [1.35–1.38] ±2% |
| arguana rrf3: nDCG@10, nDCG@10 | 0.584 [0.584–0.584] ±0% | — |
| arguana rrf3: mean, ms | 8.05 [8.02–8.36] ±2% | — |
| arguana rrf3: p50, ms | 6.89 [6.82–7.18] ±2% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — paradedb pg_search 0.27.1, pgvector 0.8.6 — nucleus 9842ac249+changes — 2026-12-05T13:06:27+00:00

The vectors are made once, before: `KINDS=dense bash
target/bench-tools/embed-all.sh` and `KINDS=sparse SETS="scifact nfcorpus
arguana" bash target/bench-tools/embed-all.sh` (or `bench/text/embed.py`,
a set a process).

### PostgreSQL's text search through pg-compat

`bench/text/tsearch.py` (PLAN.md §M14.21 T8a; `bash bench/all.sh
tsearch`): what PostgreSQL clients write for a GIN index, `SELECT
count(*) FROM docs WHERE to_tsvector('english', body) @@
plainto_tsquery('english', q)` (all the query's words) or
`websearch_to_tsquery('english', 'w1 or w2 …')` (any), a BEIR query a
statement.  nucleus through PostgreSQL's protocol (psycopg, the time at
the client), the call rewritten to the text index's `@@` (`english`), and
over a stored `tsvector` column without an index ("values", computed as
PostgreSQL computes them); PostgreSQL 18 with `CREATE INDEX … USING gin
(to_tsvector('english', body))` (the server's `\timing`):

| tsearch | nucleus | nucleus, pg-compat | postgresql |
|---|---:|---:|---:|
| scifact: index built, ms | 115 [113–121] ±3% | — | 757 [741–855] ±6% |
| scifact all index: mean, ms | — | 0.161 [0.157–0.166] ±2% | — |
| scifact all index: p50, ms | — | 0.157 [0.153–0.162] ±2% | — |
| scifact all index: found, documents | — | 29.0 [29.0–29.0] ±0% | — |
| scifact all values: mean, ms | — | 16.2 [15.7–16.7] ±2% | — |
| scifact all values: p50, ms | — | 15.7 [15.6–16.2] ±2% | — |
| scifact all values: found, documents | — | 29.0 [29.0–29.0] ±0% | — |
| scifact any index: mean, ms | — | 0.379 [0.379–0.426] ±5% | — |
| scifact any index: p50, ms | — | 0.379 [0.377–0.403] ±3% | — |
| scifact any index: found, documents | — | 750,257 [750,257–750,257] ±0% | — |
| scifact any values: mean, ms | — | 16.7 [16.2–17.2] ±3% | — |
| scifact any values: p50, ms | — | 16.4 [16.1–16.6] ±2% | — |
| scifact any values: found, documents | — | 750,257 [750,257–750,257] ±0% | — |
| nfcorpus: index built, ms | 105 [103–106] ±1% | — | 576 [554–583] ±3% |
| nfcorpus all index: mean, ms | — | 0.123 [0.123–0.126] ±1% | — |
| nfcorpus all index: p50, ms | — | 0.122 [0.121–0.123] ±1% | — |
| nfcorpus all index: found, documents | — | 2,790 [2,790–2,790] ±0% | — |
| nfcorpus all values: mean, ms | — | 12.0 [11.9–12.8] ±3% | — |
| nfcorpus all values: p50, ms | — | 11.7 [11.6–12.4] ±3% | — |
| nfcorpus all values: found, documents | — | 2,790 [2,790–2,790] ±0% | — |
| nfcorpus any index: mean, ms | — | 0.176 [0.164–0.194] ±6% | — |
| nfcorpus any index: p50, ms | — | 0.159 [0.144–0.174] ±7% | — |
| nfcorpus any index: found, documents | — | 160,305 [160,305–160,305] ±0% | — |
| nfcorpus any values: mean, ms | — | 12.1 [12.0–12.6] ±2% | — |
| nfcorpus any values: p50, ms | — | 11.9 [11.8–12.4] ±2% | — |
| nfcorpus any values: found, documents | — | 160,305 [160,305–160,305] ±0% | — |
| fiqa: index built, ms | 565 [564–573] ±1% | — | 1,646 [1,635–1,691] ±1% |
| fiqa all index: mean, ms | — | 0.254 [0.247–0.261] ±2% | — |
| fiqa all index: p50, ms | — | 0.242 [0.234–0.247] ±2% | — |
| fiqa all index: found, documents | — | 13,878 [13,878–13,878] ±0% | — |
| fiqa all values: mean, ms | — | 73.4 [73.4–77.3] ±2% | — |
| fiqa all values: p50, ms | — | 72.8 [72.7–75.6] ±2% | — |
| fiqa all values: found, documents | — | 13,878 [13,878–13,878] ±0% | — |
| fiqa any index: mean, ms | — | 1.43 [1.43–1.47] ±1% | — |
| fiqa any index: p50, ms | — | 1.35 [1.34–1.39] ±1% | — |
| fiqa any index: found, documents | — | 11,473,938 [11,473,938–11,473,938] ±0% | — |
| fiqa any values: mean, ms | — | 76.1 [75.9–76.9] ±1% | — |
| fiqa any values: p50, ms | — | 75.5 [75.4–76.1] ±0% | — |
| fiqa any values: found, documents | — | 11,473,938 [11,473,938–11,473,938] ±0% | — |
| scifact all: mean, ms | — | — | 0.081 [0.080–0.082] ±1% |
| scifact all: p50, ms | — | — | 0.078 [0.078–0.079] ±1% |
| scifact all: found, documents | — | — | 29.0 [29.0–29.0] ±0% |
| scifact any: mean, ms | — | — | 16.9 [16.8–17.1] ±1% |
| scifact any: p50, ms | — | — | 0.670 [0.659–0.682] ±1% |
| scifact any: found, documents | — | — | 739,735 [739,735–739,735] ±0% |
| nfcorpus all: mean, ms | — | — | 0.060 [0.059–0.063] ±4% |
| nfcorpus all: p50, ms | — | — | 0.058 [0.057–0.061] ±3% |
| nfcorpus all: found, documents | — | — | 2,745 [2,745–2,745] ±0% |
| nfcorpus any: mean, ms | — | — | 0.158 [0.152–0.189] ±9% |
| nfcorpus any: p50, ms | — | — | 0.108 [0.102–0.129] ±9% |
| nfcorpus any: found, documents | — | — | 158,593 [158,593–158,593] ±0% |
| fiqa all: mean, ms | — | — | 0.231 [0.228–0.239] ±2% |
| fiqa all: p50, ms | — | — | 0.196 [0.193–0.201] ±2% |
| fiqa all: found, documents | — | — | 12,230 [12,230–12,230] ±0% |
| fiqa any: mean, ms | — | — | 7.82 [7.80–8.17] ±2% |
| fiqa any: p50, ms | — | — | 5.06 [5.02–5.37] ±3% |
| fiqa any: found, documents | — | — | 10,483,362 [10,483,362–10,483,362] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T13:29:36+00:00

A search page's query (`bash bench/all.sh tsearch-rank`; PLAN.md §M14.21
T8b): the ten best matches by `ts_rank(to_tsvector('english', body), q)`,
`id` breaking ties, and with each one's `ts_headline('english', body,
q)`; nDCG@10 and the ms of a query.  Both analyze every matching row's
text again for `ts_rank` — the "any" queries rank ~750,000 matches each;
nucleus's own BM25 ranking of the same corpora (above) is the fast way:

| tsearch-rank | nucleus | nucleus, pg-compat | postgresql |
|---|---:|---:|---:|
| scifact: index built, ms | 116 [115–140] ±9% | — | 743 [741–807] ±4% |
| scifact all index: mean, ms | — | 0.145 [0.143–0.146] ±1% | — |
| scifact all index: p50, ms | — | 0.141 [0.140–0.143] ±1% | — |
| scifact all index: found, documents | — | 29.0 [29.0–29.0] ±0% | — |
| scifact any index: mean, ms | — | 0.321 [0.316–0.325] ±1% | — |
| scifact any index: p50, ms | — | 0.315 [0.308–0.319] ±1% | — |
| scifact any index: found, documents | — | 750,257 [750,257–750,257] ±0% | — |
| scifact all rank: mean, ms | — | 0.167 [0.162–0.169] ±2% | 0.115 [0.109–0.147] ±13% ⚠ |
| scifact all rank: p50, ms | — | 0.155 [0.150–0.156] ±2% | 0.099 [0.096–0.104] ±4% |
| scifact all rank: nDCG@10, nDCG@10 | — | 0.075 [0.075–0.075] ±0% | 0.075 [0.075–0.075] ±0% |
| scifact all headline: mean, ms | — | 0.189 [0.186–0.189] ±1% | 0.132 [0.132–0.142] ±3% |
| scifact all headline: p50, ms | — | 0.163 [0.160–0.164] ±1% | 0.107 [0.106–0.114] ±3% |
| scifact all headline: nDCG@10, nDCG@10 | — | 0.075 [0.075–0.075] ±0% | 0.075 [0.075–0.075] ±0% |
| scifact any rank: mean, ms | — | 230 [226–231] ±1% | 308 [306–311] ±1% |
| scifact any rank: p50, ms | — | 241 [237–243] ±1% | 305 [304–308] ±1% |
| scifact any rank: nDCG@10, nDCG@10 | — | 0.572 [0.572–0.572] ±0% | 0.568 [0.568–0.568] ±0% |
| scifact any headline: mean, ms | — | 232 [228–236] ±1% | 309 [308–310] ±0% |
| scifact any headline: p50, ms | — | 244 [239–248] ±2% | 308 [305–310] ±1% |
| scifact any headline: nDCG@10, nDCG@10 | — | 0.572 [0.572–0.572] ±0% | 0.568 [0.568–0.568] ±0% |
| nfcorpus: index built, ms | 94.2 [93.5–104] ±5% | — | 554 [550–558] ±1% |
| nfcorpus all index: mean, ms | — | 0.106 [0.105–0.117] ±5% | — |
| nfcorpus all index: p50, ms | — | 0.104 [0.102–0.109] ±3% | — |
| nfcorpus all index: found, documents | — | 2,790 [2,790–2,790] ±0% | — |
| nfcorpus any index: mean, ms | — | 0.138 [0.136–0.158] ±6% | — |
| nfcorpus any index: p50, ms | — | 0.117 [0.117–0.137] ±7% | — |
| nfcorpus any index: found, documents | — | 160,305 [160,305–160,305] ±0% | — |
| nfcorpus all rank: mean, ms | — | 1.05 [1.03–1.09] ±2% | 1.15 [1.14–1.17] ±1% |
| nfcorpus all rank: p50, ms | — | 0.289 [0.282–0.306] ±3% | 0.212 [0.206–0.216] ±2% |
| nfcorpus all rank: nDCG@10, nDCG@10 | — | 0.207 [0.207–0.207] ±0% | 0.203 [0.203–0.203] ±0% |
| nfcorpus all headline: mean, ms | — | 1.37 [1.35–1.43] ±2% | 1.52 [1.50–1.53] ±1% |
| nfcorpus all headline: p50, ms | — | 0.413 [0.405–0.438] ±3% | 0.341 [0.338–0.345] ±1% |
| nfcorpus all headline: nDCG@10, nDCG@10 | — | 0.207 [0.207–0.207] ±0% | 0.203 [0.203–0.203] ±0% |
| nfcorpus any rank: mean, ms | — | 48.9 [48.2–49.8] ±1% | 62.1 [61.8–62.3] ±0% |
| nfcorpus any rank: p50, ms | — | 21.0 [20.6–21.3] ±1% | 26.9 [26.1–27.4] ±2% |
| nfcorpus any rank: nDCG@10, nDCG@10 | — | 0.304 [0.304–0.304] ±0% | 0.299 [0.299–0.299] ±0% |
| nfcorpus any headline: mean, ms | — | 50.0 [49.0–51.6] ±2% | 63.1 [62.9–63.4] ±0% |
| nfcorpus any headline: p50, ms | — | 22.1 [22.0–23.6] ±3% | 27.9 [27.5–28.2] ±1% |
| nfcorpus any headline: nDCG@10, nDCG@10 | — | 0.304 [0.304–0.304] ±0% | 0.299 [0.299–0.299] ±0% |
| scifact all: mean, ms | — | — | 0.081 [0.078–0.084] ±3% |
| scifact all: p50, ms | — | — | 0.078 [0.075–0.080] ±2% |
| scifact all: found, documents | — | — | 29.0 [29.0–29.0] ±0% |
| scifact any: mean, ms | — | — | 16.9 [16.6–17.3] ±1% |
| scifact any: p50, ms | — | — | 0.662 [0.644–0.686] ±3% |
| scifact any: found, documents | — | — | 739,735 [739,735–739,735] ±0% |
| nfcorpus all: mean, ms | — | — | 0.058 [0.057–0.060] ±2% |
| nfcorpus all: p50, ms | — | — | 0.056 [0.056–0.058] ±2% |
| nfcorpus all: found, documents | — | — | 2,745 [2,745–2,745] ±0% |
| nfcorpus any: mean, ms | — | — | 0.151 [0.149–0.153] ±1% |
| nfcorpus any: p50, ms | — | — | 0.100 [0.097–0.103] ±2% |
| nfcorpus any: found, documents | — | — | 158,593 [158,593–158,593] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T13:51:55+00:00

## Embedding models

nucleus's local models (`bash bench/all.sh embed-speed`; §M14.22 E3: the
encoder on its own kernels, `bench/embed/speed.py`) against fastembed
0.9.1 (ONNX Runtime 1.31.1, batches of 32), the same 2,000 texts (BEIR
corpora and queries, twelve languages' word lists), tokens counted by
the models' tokenizers, cut to 512; on one thread and on all.  fastembed
runs the publisher's own f32 ONNX export — and, for bge, its default
(Qdrant's optimized export).  The vectors agree with ONNX Runtime's at
cosine ≥ 0.9999998 a text (`bench/embed/encoder.py`).  The models' files
come first: `target/ann-data/.venv/bin/python bench/embed/models.py`.

| embed-speed | nucleus | fastembed, publisher's f32 ONNX | fastembed, its default (Qdrant's) |
|---|---:|---:|---:|
| bge-small-en-v1.5, 1 thread: tokens/s, tokens/s | 1,611 [1,552–1,633] ±3% | 492 [482–503] ±2% | 504 [502–509] ±1% |
| bge-small-en-v1.5, 1 thread: texts/s, texts/s | 9.78 [9.43–9.92] ±3% | 2.99 [2.93–3.06] ±2% | 3.06 [3.05–3.09] ±1% |
| bge-small-en-v1.5, 10 threads: tokens/s, tokens/s | 9,938 [9,275–10,760] ±7% | 2,451 [2,166–2,729] ±11% ⚠ | 2,403 [2,193–2,557] ±8% |
| bge-small-en-v1.5, 10 threads: texts/s, texts/s | 60.4 [56.3–65.4] ±7% | 14.9 [13.2–16.6] ±11% ⚠ | 14.6 [13.3–15.5] ±8% |
| multilingual-e5-small, 1 thread: tokens/s, tokens/s | 1,604 [1,571–1,617] ±1% | 501 [493–502] ±1% | — |
| multilingual-e5-small, 1 thread: texts/s, texts/s | 9.55 [9.35–9.62] ±1% | 2.98 [2.94–2.99] ±1% | — |
| multilingual-e5-small, 10 threads: tokens/s, tokens/s | 10,580 [9,298–10,725] ±8% | 2,724 [2,363–2,724] ±8% | — |
| multilingual-e5-small, 10 threads: texts/s, texts/s | 63.0 [55.3–63.8] ±8% | 16.2 [14.1–16.2] ±8% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — fastembed 0.9.1 — nucleus 9842ac249+changes — 2026-12-05T14:59:30+00:00

End to end in a server (`bash bench/all.sh embed-beir`; §M14.22 E8b,
`bench/embed/beir.py`): BEIR's corpora loaded into a table with an
embedding column and a chunk table (`BY sentences SIZE 200 USING bge`)
with its own, HNSW on both, made empty first; bge-small-en-v1.5 by
`USING local`, the server's background worker, the server killed once
halfway, and a tenth of the documents rewritten and a twentieth deleted,
then put back (the chunks and vectors the same, bit for bit).  nDCG@10
of documents ranked directly and by their best chunk, beside exact
search over the same vectors and over fastembed's:

| embed-beir | nucleus |
|---|---:|
| scifact: documents, count | 5,183 [5,183–5,183] ±0% |
| scifact: chunks, count | 11,884 [11,884–11,884] ±0% |
| scifact: vectors, count | 17,067 [17,067–17,067] ±0% |
| scifact: vectors/s, vectors/s | 51.0 [45.7–51.8] ±7% |
| scifact: tokens/s, tokens/s | 10,244 [9,177–10,390] ±7% |
| nfcorpus: documents, count | 3,633 [3,633–3,633] ±0% |
| nfcorpus: chunks, count | 8,748 [8,748–8,748] ±0% |
| nfcorpus: vectors, count | 12,381 [12,381–12,381] ±0% |
| nfcorpus: vectors/s, vectors/s | 50.2 [47.9–50.2] ±3% |
| nfcorpus: tokens/s, tokens/s | 10,232 [9,763–10,238] ±3% |
| arguana: documents, count | 8,674 [8,674–8,674] ±0% |
| arguana: chunks, count | 13,215 [13,215–13,215] ±0% |
| arguana: vectors, count | 21,889 [21,889–21,889] ±0% |
| arguana: vectors/s, vectors/s | 66.6 [57.0–66.8] ±9% |
| arguana: tokens/s, tokens/s | 10,553 [9,027–10,582] ±9% |
| scifact: nDCG@10, documents, nDCG@10 | 0.720 [0.720–0.720] ±0% |
| scifact: nDCG@10, chunks, nDCG@10 | 0.709 [0.709–0.709] ±0% |
| scifact: nDCG@10, documents, exact, nDCG@10 | 0.720 [0.720–0.720] ±0% |
| scifact: nDCG@10, fastembed, exact, nDCG@10 | 0.720 [0.720–0.720] ±0% |
| scifact: nDCG@10, documents after, nDCG@10 | 0.720 [0.720–0.720] ±0% |
| scifact: nDCG@10, chunks after, nDCG@10 | 0.710 [0.710–0.710] ±0% |
| nfcorpus: nDCG@10, documents, nDCG@10 | 0.338 [0.338–0.338] ±0% |
| nfcorpus: nDCG@10, chunks, nDCG@10 | 0.340 [0.340–0.340] ±0% |
| nfcorpus: nDCG@10, documents, exact, nDCG@10 | 0.338 [0.338–0.338] ±0% |
| nfcorpus: nDCG@10, fastembed, exact, nDCG@10 | 0.338 [0.338–0.338] ±0% |
| nfcorpus: nDCG@10, documents after, nDCG@10 | 0.338 [0.338–0.338] ±0% |
| nfcorpus: nDCG@10, chunks after, nDCG@10 | 0.338 [0.337–0.339] ±0% |
| arguana: nDCG@10, documents, nDCG@10 | 0.597 [0.597–0.597] ±0% |
| arguana: nDCG@10, chunks, nDCG@10 | 0.577 [0.577–0.577] ±0% |
| arguana: nDCG@10, documents, exact, nDCG@10 | 0.597 [0.597–0.597] ±0% |
| arguana: nDCG@10, fastembed, exact, nDCG@10 | 0.597 [0.597–0.597] ±0% |
| arguana: nDCG@10, documents after, nDCG@10 | 0.598 [0.598–0.598] ±0% |
| arguana: nDCG@10, chunks after, nDCG@10 | 0.577 [0.577–0.577] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T17:28:45+00:00

## Memory stores

**LongMemEval** (`bash bench/all.sh longmemeval`; PLAN.md §M14.24 R1,
`bench/memory/longmemeval.py`): LongMemEval_S (cleaned; Wu et al., ICLR
2025) — 470 questions, each a subject of a memory store whose memories
are its history's user turns (114,902; bge-small-en-v1.5 by `USING
local`, made by the server's queue), the abstention questions left out
and 51 without evidence on the user side skipped, as the paper's code
does; its metrics (`recall_all@k`, `ndcg_any@k`), turns and sessions (the
first `k` distinct sessions of the ranked turns).  "paper BM25" is its
`flat-bm25` (rank_bm25's Okapi over tokens split on spaces, an index per
question), re-implemented in the script; times client to server over
loopback TCP.  The data: `curl -L -o
target/memory-data/longmemeval_s_cleaned.json
https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/longmemeval_s_cleaned.json`.

| longmemeval | recall | bm25 | vector | vector exact | paper bm25 | nucleus |
|---|---:|---:|---:|---:|---:|---:|
| T R@5, score | 0.680 [0.680–0.680] ±0% | 0.632 [0.632–0.632] ±0% | 0.613 [0.613–0.613] ±0% | 0.613 [0.613–0.613] ±0% | 0.489 [0.489–0.489] ±0% | — |
| T R@10, score | 0.819 [0.819–0.819] ±0% | 0.737 [0.737–0.737] ±0% | 0.780 [0.780–0.780] ±0% | 0.780 [0.780–0.780] ±0% | 0.592 [0.592–0.592] ±0% | — |
| T R@50, score | 0.959 [0.959–0.959] ±0% | 0.864 [0.864–0.864] ±0% | 0.955 [0.955–0.955] ±0% | 0.955 [0.955–0.955] ±0% | 0.768 [0.768–0.768] ±0% | — |
| T N@5, score | 0.687 [0.687–0.687] ±0% | 0.659 [0.659–0.659] ±0% | 0.630 [0.630–0.630] ±0% | 0.630 [0.630–0.630] ±0% | 0.525 [0.525–0.525] ±0% | — |
| T N@10, score | 0.728 [0.728–0.728] ±0% | 0.692 [0.692–0.692] ±0% | 0.677 [0.677–0.677] ±0% | 0.677 [0.677–0.677] ±0% | 0.561 [0.561–0.561] ±0% | — |
| T N@50, score | 0.757 [0.757–0.757] ±0% | 0.722 [0.722–0.722] ±0% | 0.712 [0.712–0.712] ±0% | 0.712 [0.712–0.712] ±0% | 0.606 [0.606–0.606] ±0% | — |
| S R@5, score | 0.897 [0.897–0.897] ±0% | 0.828 [0.828–0.828] ±0% | 0.912 [0.912–0.912] ±0% | 0.912 [0.912–0.912] ±0% | 0.685 [0.685–0.685] ±0% | — |
| S R@10, score | 0.962 [0.962–0.962] ±0% | 0.897 [0.897–0.897] ±0% | 0.969 [0.969–0.969] ±0% | 0.969 [0.969–0.969] ±0% | 0.785 [0.785–0.785] ±0% | — |
| S N@5, score | 0.908 [0.908–0.908] ±0% | 0.856 [0.856–0.856] ±0% | 0.905 [0.905–0.905] ±0% | 0.905 [0.905–0.905] ±0% | 0.700 [0.700–0.700] ±0% | — |
| S N@10, score | 0.923 [0.923–0.923] ±0% | 0.874 [0.874–0.874] ±0% | 0.917 [0.917–0.917] ±0% | 0.917 [0.917–0.917] ±0% | 0.733 [0.733–0.733] ±0% | — |
| recall, not analyzed: median, ms | — | — | — | — | — | 16.7 [16.5–17.0] ±2% |
| recall, not analyzed: p95, ms | — | — | — | — | — | 23.0 [21.9–24.5] ±6% |
| bm25, not analyzed: median, ms | — | — | — | — | — | 3.52 [3.36–3.59] ±3% |
| bm25, not analyzed: p95, ms | — | — | — | — | — | 4.42 [4.12–4.52] ±5% |
| vector, not analyzed: median, ms | — | — | — | — | — | 1.20 [1.18–1.26] ±4% |
| vector, not analyzed: p95, ms | — | — | — | — | — | 1.58 [1.32–1.64] ±10% ⚠ |
| recall, analyzed: median, ms | — | — | — | — | — | 4.80 [4.74–4.99] ±3% |
| recall, analyzed: p95, ms | — | — | — | — | — | 6.00 [5.84–6.22] ±3% |
| bm25, analyzed: median, ms | — | — | — | — | — | 3.34 [3.32–3.48] ±2% |
| bm25, analyzed: p95, ms | — | — | — | — | — | 4.36 [4.23–4.47] ±2% |
| vector, analyzed: median, ms | — | — | — | — | — | 1.15 [1.15–1.17] ±2% |
| vector, analyzed: p95, ms | — | — | — | — | — | 1.43 [1.24–1.55] ±9% |
| recall, k=10, analyzed: median, ms | — | — | — | — | — | 3.73 [3.68–3.85] ±2% |
| recall, k=10, analyzed: p95, ms | — | — | — | — | — | 4.73 [4.61–4.87] ±3% |
| REMEMBER: median, ms | — | — | — | — | — | 30.0 [28.8–31.3] ±5% |
| REMEMBER: p95, ms | — | — | — | — | — | 59.8 [59.2–61.5] ±4% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T18:57:48+00:00

**In the process** (`bash bench/all.sh recall`; PLAN.md §M14.24 R4,
`tests/recall_bench.rs`): a store of 100,000 memories of 1,000 subjects
(8 made-up words each), real files, the hashing model (64 dimensions —
the database's time, not a model's), analyzed, `embedding.pending =
wait`; 1,000 questions of 3 words, a statement parsed once and run with
parameters, and again with a request id given (`REQUEST_ID=gen`).  The
target: `recall(…, 10)` under 1 ms at the median.

| recall | nucleus (ms) | request id (ms) |
|---|---:|---:|
| recall, a question a statement: p50 | 0.696 [0.691–0.722] ±2% | 1.25 [1.24–1.35] ±3% |
| recall, a question a statement: p95 | 0.745 [0.709–0.872] ±9% | 1.58 [1.50–1.60] ±3% |
| recall, 16 questions a statement: p50 | 0.530 [0.523–0.544] ±2% | 0.578 [0.574–0.583] ±1% |
| recall, 16 questions a statement: p95 | 0.543 [0.533–0.610] ±6% | 0.602 [0.580–0.638] ±4% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:02:43+00:00

## Erasure

`bash bench/all.sh erasure` (PLAN.md §M14.24 R2,
`crates/sql/tests/erasure_bench.rs`): a table of 100,000 rows of 1,000
subjects — a subject column, a text with a text index, a 4-dimensional
vector with an HNSW index — on real files; a subject's 100 texts are
planted, erased by `FORGET SUBJECT`, and every file searched for them
(`Kv::find_bytes`: the files raw, the data file's leaves and internal
nodes decoded, an LSM tree's runs' blocks decompressed).

| erasure | nucleus |
|---|---:|
| loaded, MiB | 83.0 [83.0–83.0] ±0% |
| planted texts found, before, places | 100 [100–100] ±0% |
| planted texts found, after DELETE, places | 100 [100–100] ±0% |
| planted texts found, after the upkeep and a vacuum, places | 100 [100–100] ±0% |
| the search of the files, ms | 72.4 [71.2–83.1] ±7% |
| DELETE a subject's rows, ms | 3.59 [3.43–3.68] ±6% |
| FORGET SUBJECT, ms | 361 [356–380] ±4% |
| planted texts found, after FORGET SUBJECT, places | 0.000 [0.000–0.000] ±0% |
| after the erasures, MiB | 69.0 [60.0–69.0] ±6% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:05:16+00:00

A `DELETE` removes the rows from what queries see, not from the files:
the old versions, the WAL and the freed pages still hold every planted
text after the indexes' upkeep and a vacuum.  `FORGET SUBJECT` scrubs
them — the search finds none — and the files shrink with it.

With the table in an LSM tree (`ERASURE_ENGINE=lsm`; issue #26; one run
on this machine, 2026-11-28, not yet a bench/all.sh step): `FORGET
SUBJECT` takes ≈440 ms (≈360 ms with the B+tree in the same run): the
scrub merges the tree's runs into one, what was deleted left out, and
zeroes the ones it replaces.  The planted texts are found 0 times after.

## Backups

`bash bench/all.sh backup` (`bench/backup.py`; PLAN.md §M14.24 R6,
§M14.18 O3, O3c): `BACKUP TO` and `nucleus restore` on real files, each
with the `nucleus sql` process's start, every restore checked against
the database.  Three databases: 100,000 notes of 1,000 subjects (a
subject column, a B-tree index on it, a text index on the note) and
100,000 rows of a table of no one, analyzed — backed up with the notes'
rows sealed under their subjects' keys (finding each row's subjects, the
HMAC of its subject, ChaCha20-Poly1305) and without; a table of
1,000,000 rows of about 110 bytes with a B-tree index, backed up into
one repository one change after another — the chain of six restored,
and the full backup after it; and 1,000,000 rows of text of about 90
bytes, `BACKUP FULL` and its restore, compressed (LZ4 block) and
encrypted.

| backup | nucleus |
|---|---:|
| BACKUP TO, the notes' rows sealed under their subjects' keys, s | 0.545 [0.541–0.558] ±1% |
| BACKUP TO, the notes' rows sealed under their subjects' keys: stored, MiB | 16.5 [16.5–16.5] ±0% |
| BACKUP TO, the same with no subject column (nothing sealed), s | 0.165 [0.163–0.167] ±1% |
| BACKUP TO, the same with no subject column (nothing sealed): stored, MiB | 4.02 [4.02–4.02] ±0% |
| nucleus restore, sealed, s | 0.772 [0.766–0.783] ±1% |
| nucleus restore, unsealed, s | 0.625 [0.623–0.646] ±1% |
| BACKUP TO, the first: full, s | 0.697 [0.695–0.713] ±1% |
| BACKUP TO, the first: full: stored, MiB | 29.2 [29.2–29.2] ±0% |
| BACKUP TO, nothing changed, s | 0.021 [0.020–0.021] ±3% |
| BACKUP TO, nothing changed: stored, MiB | 0.000194 [0.000194–0.000194] ±0% |
| BACKUP TO, 10,000 rows updated, adjacent (1 %), s | 0.034 [0.031–0.034] ±3% |
| BACKUP TO, 10,000 rows updated, adjacent (1 %): stored, MiB | 0.284 [0.284–0.284] ±0% |
| BACKUP TO, 10,000 rows updated, every 100th (1 %: nearly every leaf), s | 0.457 [0.456–0.474] ±2% |
| BACKUP TO, 10,000 rows updated, every 100th (1 %: nearly every leaf): stored, MiB | 0.299 [0.299–0.299] ±0% |
| BACKUP TO, 100 rows updated, every 10,000th, s | 0.065 [0.064–0.066] ±2% |
| BACKUP TO, 100 rows updated, every 10,000th: stored, MiB | 0.004 [0.004–0.004] ±0% |
| BACKUP TO, 10,000 rows deleted, adjacent, s | 0.445 [0.436–0.454] ±2% |
| BACKUP TO, 10,000 rows deleted, adjacent: stored, MiB | 0.048 [0.048–0.048] ±0% |
| BACKUP FULL TO, s | 0.698 [0.697–0.719] ±1% |
| BACKUP FULL TO: stored, MiB | 29.0 [29.0–29.0] ±0% |
| nucleus restore, the chain of 6, s | 1.24 [1.21–1.48] ±9% |
| nucleus restore, the full one after it, s | 1.14 [1.13–1.18] ±2% |
| BACKUP FULL TO, compressed (LZ4 block), s | 0.698 [0.695–0.710] ±1% |
| BACKUP FULL TO, compressed (LZ4 block): stored, MiB | 29.2 [29.2–29.2] ±0% |
| nucleus restore, compressed (LZ4 block), s | 1.37 [1.22–1.43] ±7% |
| BACKUP FULL TO, compressed and encrypted (ChaCha20-Poly1305), s | 0.773 [0.766–0.783] ±1% |
| BACKUP FULL TO, compressed and encrypted (ChaCha20-Poly1305): stored, MiB | 29.2 [29.2–29.2] ±0% |
| nucleus restore, compressed and encrypted (ChaCha20-Poly1305), s | 1.24 [1.22–1.27] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus nucleus 0.1.0 — nucleus 9842ac249+changes — 2026-12-05T19:05:38+00:00

A backup costs what changed, not the database: the tree walk skips the
subtrees both branches share, and only the leaves left are compared —
when changes touch nearly every leaf ("every 100th"), that is nearly the
whole table read on both sides, still under the full backup's time at a
hundredth of its bytes.  After `FORGET SUBJECT` the restore of the same
backup leaves that subject's rows out.

## Changing a column's type

`bash bench/all.sh retype` (PLAN.md §M14.18 O5,
`crates/sql/tests/retype_bench.rs`): `ALTER TABLE t ALTER COLUMN v TYPE
… [CONCURRENTLY]` on real files, a table of 1,000,000 rows (`id` the
key, `g`, `v` with a B-tree index, `s` text of about 12 bytes), `v`
changed from `integer` to `bigint` and back.  Under writes, another
session updates single rows by key (`g` and `v`) as fast as it can,
retrying conflicts; the transactional form is tried three times a run.

| retype | nucleus |
|---|---:|
| idle, ALTER COLUMN … TYPE, s | 0.002 [0.001–0.212] ±126% ⚠ |
| idle, ALTER COLUMN … TYPE CONCURRENTLY, s | 6.16 [6.11–6.19] ±4% |
| a writer alone, updates/s | 4,364 [4,157–4,448] ±3% |
| a writer alone: p50, ms | 0.217 [0.216–0.218] ±0% |
| a writer alone: p99, ms | 0.401 [0.399–0.519] ±16% ⚠ |
| under writes, ALTER COLUMN … TYPE, s | 0.000339 [0.000317–0.889] ±127% ⚠ |
| under writes, TYPE: not done in 3 tries, runs | 0.000 [0.000–0.000] ±0% |
| under writes, TYPE: the writer, updates/s | 2,804,276 [3,454–3,551,445] ±87% ⚠ |
| under writes, TYPE: the writer's p50, ms | 0.184 [0.172–0.437] ±47% ⚠ |
| under writes, TYPE: the writer's p99, ms | 0.547 [0.253–0.569] ±40% ⚠ |
| under writes, ALTER COLUMN … TYPE CONCURRENTLY, s | 9.06 [8.88–9.34] ±5% |
| under writes, TYPE CONCURRENTLY: not done in 3 tries, runs | 0.000 [0.000–0.000] ±0% |
| under writes, TYPE CONCURRENTLY: the writer, updates/s | 3,987 [3,834–4,033] ±6% |
| under writes, TYPE CONCURRENTLY: the writer's p50, ms | 0.199 [0.197–0.207] ±8% |
| under writes, TYPE CONCURRENTLY: the writer's p99, ms | 2.04 [1.98–2.22] ±8% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:07:24+00:00

The transactional form no longer rewrites a row here (issue #18, step 2:
values are stored by what they are): `integer` → `bigint` is the catalog
alone, about 2 ms, and the way back a check of the rows, 0.2–0.26 s (the
upper ends of the intervals: the median takes the two directions
together).  It finishes in every run under writes too — before, it read
every row in one transaction and some row was written before it
committed — and takes so little time that the writer's rate measured
during it means nothing.  `CONCURRENTLY` still rewrites: it finishes in
each run, the writer at its rate alone; its p99 rises where it meets a
part (up to 4,096 rows) being written.  Each row is written twice (its
hidden value, then the rewrite) and the old index's entries are removed
in parts, each a transaction of its own: 6.2 s on an idle table, 9.1 s
under writes.

## Sealing a page

What an 8 KiB page costs to seal on one core (`bash bench/all.sh
page-crypto`; PLAN.md §M14.30 K2a, `crates/storage/tests/page_crypto_speed.rs`,
the best of three passes over 32 MiB): the checksum pages carry in the
clear against the AEADs — RFC 8439's, the misuse-resistant ChaCha20 one
(`nucleus_crypto::siv`, RFC 8452's structure with ChaCha20) and
AES-256-GCM-SIV by the CPU's instructions (`nucleus_kernels::aes`), which
encrypted files use where the CPU has them; then in the store (K2b, K2c):
400,000 rows of 100-byte values written in batches of 1,000 (each a WAL
record, synced) and checkpointed (a 52 MB data file), then scanned whole
three times through an 8 MiB buffer pool — every page read from the file
and, encrypted, opened again (the file in the OS's cache: the cipher's
cost undiluted).

| page-crypto | nucleus |
|---|---:|
| crc32c: MB/s, MB/s | 22,679 [21,858–22,822] ±2% |
| crc32c: µs a page, µs | 0.361 [0.359–0.375] ±2% |
| chacha20-poly1305 seal: MB/s, MB/s | 664 [645–665] ±1% |
| chacha20-poly1305 seal: µs a page, µs | 12.3 [12.3–12.7] ±1% |
| siv seal (in place): MB/s, MB/s | 670 [667–670] ±0% |
| siv seal (in place): µs a page, µs | 12.2 [12.2–12.3] ±0% |
| siv seal + open: MB/s, MB/s | 334 [332–335] ±0% |
| siv seal + open: µs a page, µs | 24.5 [24.5–24.7] ±0% |
| aes-gcm-siv seal (in place): MB/s, MB/s | 4,946 [4,932–4,949] ±0% |
| aes-gcm-siv seal (in place): µs a page, µs | 1.66 [1.66–1.66] ±0% |
| aes-gcm-siv seal + open: MB/s, MB/s | 2,486 [2,472–2,490] ±0% |
| aes-gcm-siv seal + open: µs a page, µs | 3.30 [3.29–3.31] ±0% |
| in the clear: scan, ms | 50.6 [49.7–51.9] ±2% |
| chacha20-siv: load + checkpoint, ms | 275 [274–280] ±1% |
| chacha20-siv: scan, ms | 132 [131–138] ±2% |
| aes-gcm-siv: load + checkpoint, ms | 148 [146–167] ±6% |
| aes-gcm-siv: scan, ms | 59.3 [59.0–59.7] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:16:30+00:00

The AEADs' parts (`bash bench/all.sh aead`; `nucleus-crypto`'s speed
test): ChaCha20 runs four blocks side by side and Poly1305 in 64-bit
limbs, portable Rust the compiler vectorizes.

| aead | nucleus (MB/s) |
|---|---:|
| chacha20 | 999 [913–1,002] ±4% |
| chacha20, a block at a time | 625 [622–625] ±0% |
| poly1305 | 2,198 [2,173–2,200] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:17:20+00:00

AES-256-GCM-SIV by size (`bash bench/all.sh aes`; `nucleus-kernels`'
`aes_speed`): by ARMv8's AES and PMULL — POLYVAL eight blocks at a time,
reduced once, the counter blocks encrypted eight at a time, a fixed
~0.25 µs a message besides (its keys from the nonce, the powers of H) —
and the portable, constant-time AES for a file opened on a CPU without
the instructions.  A page is sealed when it is written and opened when
it is read from the file — never while it is cached.

| aes | nucleus (µs) |
|---|---:|
| instructions, 64 bytes: seal | 0.295 [0.295–0.301] ±1% |
| instructions, 64 bytes: open | 0.301 [0.301–0.309] ±10% ⚠ |
| instructions, 4096 bytes: seal | 0.970 [0.950–0.977] ±1% |
| instructions, 4096 bytes: open | 0.917 [0.917–0.943] ±2% |
| instructions, 8168 bytes: seal | 1.71 [1.71–1.75] ±1% |
| instructions, 8168 bytes: open | 1.71 [1.67–1.72] ±2% |
| instructions, 65536 bytes: seal | 11.0 [10.9–11.2] ±1% |
| instructions, 65536 bytes: open | 11.1 [11.0–11.3] ±1% |
| portable, 8168 bytes: seal | 8,781 [8,779–8,784] ±0% |
| portable, 8168 bytes: open | 8,723 [8,637–8,782] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:17:22+00:00

Through SQL (`bash bench/all.sh encrypted`; K2e, `crates/sql/tests/encrypted.rs`,
real files): 300,000 rows (`id`, `g`, a 40-byte text) inserted and
checkpointed, an aggregate over them all through an 8 MiB page cache,
and an `ORDER BY` past a 1 MB `work_mem` (its runs in scratch files,
sealed in 4 KiB blocks when the database is); encrypted with
AES-256-GCM-SIV:

| encrypted | nucleus (ms) |
|---|---:|
| in the clear: load | 294 [289–309] ±3% |
| in the clear: scan | 6.81 [6.71–6.91] ±1% |
| in the clear: sort past work_mem | 91.8 [90.1–93.1] ±1% |
| encrypted: load | 289 [283–299] ±2% |
| encrypted: scan | 7.50 [7.25–7.59] ±2% |
| encrypted: sort past work_mem | 113 [113–116] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:16:42+00:00

A new data key (`bash bench/all.sh keys`; K3f, `bench/keys.py`, `nucleus
keys <dir> rotate data` on real files): a database of 1,000,000 rows of
~210 bytes sealed again under the new key in place, 256 pages a batch —
each batch's old bytes journaled and synced, then the pages written and
synced; the rows read back the same, none in the clear.  `ROTATE KEY
data` with the server running does the same in the background, paced
while transactions run.

| keys | nucleus |
|---|---:|
| rotate data, s | 0.592 [0.586–0.594] ±0% |
| database, MB | 344 [344–344] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus nucleus 0.1.0 — nucleus 9842ac249+changes — 2026-12-05T19:20:09+00:00

Sealed rows and sealed memory stores (`bash bench/all.sh sealing`;
K4a, K4c, `crates/sql/tests/sealed.rs`, in memory): 200,000 rows of ~60
bytes over 1,000 subjects, stored `row` and `sealed`; memory stores of
1,000 subjects with a 384-dimension hashing model, `recall` of 10
averaged over 300 calls, indexed and sealed (at 100 memories a subject
the sealed one's exact ranking costs less than the shared index's
upkeep):

| sealing | nucleus |
|---|---:|
| 20 memories a subject, indexed: load, s | 2.75 [2.74–2.77] ±0% |
| 20 memories a subject, indexed: recall, ms | 0.241 [0.240–0.255] ±3% |
| 20 memories a subject, sealed: load, s | 0.516 [0.513–0.537] ±2% |
| 20 memories a subject, sealed: recall, ms | 0.346 [0.344–0.350] ±1% |
| 100 memories a subject, indexed: load, s | 23.0 [23.0–23.0] ±0% |
| 100 memories a subject, indexed: recall, ms | 18.3 [18.3–18.4] ±0% |
| 100 memories a subject, sealed: load, s | 13.8 [13.8–14.0] ±0% |
| 100 memories a subject, sealed: recall, ms | 15.2 [15.1–15.5] ±1% |
| row: load 200000 rows, ms | 180 [179–181] ±1% |
| row: scan, ms | 6.10 [5.92–6.91] ±6% |
| row: lookup, µs | 8.70 [8.55–8.80] ±1% |
| sealed: load 200000 rows, ms | 468 [451–480] ±3% |
| sealed: scan, ms | 37.7 [36.4–41.3] ±5% |
| sealed: lookup, µs | 8.93 [8.76–9.01] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:11:52+00:00

## JSON

PLAN.md §M14.15 J1–J5: the `json` type, its operators, SQL/JSON paths,
indexes and JSON Schema checks.  The usual corpora (`canada.json`:
numbers; `citm_catalog.json`: objects; `twitter.json`: strings and
Unicode), fetched by `bench/json/run.sh`.

In the process (`bash bench/all.sh json`; `bench/json`), against
`serde_json`'s `Value`; one whole file each: parse, print, read one
field of the parsed value (nucleus reads it from the stored form in
place, serde from the tree it built — the "field" row of serde is its
parse), and nucleus's stored size:

| json | nucleus | serde_json |
|---|---:|---:|
| parse (canada.json), ms | 3.81 [3.81–4.29] ±5% | 7.27 [7.26–7.28] ±0% |
| output (canada.json), ms | 4.48 [4.42–4.50] ±1% | 2.32 [2.32–2.37] ±1% |
| field (canada.json), µs | 0.017 [0.017–0.018] ±2% | 7,280 [7,257–8,116] ±5% |
| size (canada.json), KB | 1,667 [1,667–1,667] ±0% | — |
| parse (citm_catalog.json), ms | 1.67 [1.66–1.69] ±1% | 3.19 [3.18–3.19] ±0% |
| output (citm_catalog.json), ms | 0.963 [0.962–0.964] ±0% | 0.407 [0.399–0.408] ±1% |
| field (citm_catalog.json), µs | 0.023 [0.023–0.026] ±6% | 3,179 [3,174–3,189] ±0% |
| size (citm_catalog.json), KB | 407 [407–407] ±0% | — |
| parse (twitter.json), ms | 0.742 [0.738–0.745] ±0% | 1.36 [1.35–1.36] ±0% |
| output (twitter.json), ms | 0.508 [0.507–0.510] ±0% | 0.290 [0.289–0.291] ±0% |
| field (twitter.json), µs | 0.018 [0.018–0.018] ±0% | 1,357 [1,352–1,358] ±0% |
| size (twitter.json), KB | 431 [431–431] ±0% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:20:22+00:00

serde prints compact text from doubles it already holds; nucleus prints
PostgreSQL's layout from exact decimals.

Against PostgreSQL's `jsonb` (`bash bench/all.sh json-pg`;
`bench/json/pg.py`: PostgreSQL native, bench/pg.py's cluster; nucleus a
server; seconds for one statement over 50,000 rows a corpus — the
tweets, the performances, the features; the field sums, path counts and
value sums asserted equal), and the size of a whole file as one stored
value in PostgreSQL (nucleus's is in the table above):

| json-pg | nucleus | postgresql |
|---|---:|---:|
| parse (tweets), s | 0.277 [0.276–0.279] ±3% | 1.29 [1.29–1.29] ±1% |
| output (tweets), s | 0.128 [0.128–0.130] ±6% | 0.977 [0.976–0.980] ±1% |
| field (tweets), s | 0.068 [0.063–0.070] ±16% ⚠ | 0.245 [0.245–0.246] ±2% |
| path (tweets), s | 0.073 [0.071–0.074] ±15% ⚠ | 0.248 [0.247–0.249] ±2% |
| value (tweets), s | 0.069 [0.068–0.071] ±10% | 0.247 [0.247–0.247] ±1% |
| table (tweets), s | 0.060 [0.059–0.061] ±5% | 0.258 [0.257–0.259] ±1% |
| parse (performances), s | 0.083 [0.082–0.083] ±5% | 0.701 [0.700–0.702] ±1% |
| output (performances), s | 0.044 [0.043–0.044] ±14% ⚠ | 0.486 [0.485–0.487] ±1% |
| field (performances), s | 0.009 [0.009–0.009] ±10% ⚠ | 0.035 [0.035–0.035] ±2% |
| path (performances), s | 0.017 [0.017–0.017] ±3% | 0.050 [0.050–0.050] ±1% |
| value (performances), s | 0.008 [0.008–0.008] ±4% | 0.036 [0.036–0.036] ±1% |
| table (performances), s | 0.295 [0.295–0.296] ±2% | 0.314 [0.314–0.315] ±1% |
| parse (features), s | 0.024 [0.024–0.024] ±2% | 0.061 [0.061–0.061] ±3% |
| output (features), s | 0.026 [0.026–0.026] ±2% | 0.039 [0.039–0.039] ±1% |
| field (features), s | 0.004 [0.004–0.004] ±4% | 0.010 [0.010–0.010] ±6% |
| path (features), s | 0.004 [0.004–0.004] ±4% | 0.010 [0.010–0.010] ±1% |
| value (features), s | 0.004 [0.004–0.004] ±4% | 0.010 [0.010–0.010] ±2% |
| table (features), s | 0.292 [0.292–0.292] ±2% | 0.122 [0.122–0.123] ±2% |
| size (canada.json), KB | — | 2,599 [2,599–2,599] ±0% |
| size (citm_catalog.json), KB | — | 739 [739–739] ±0% |
| size (twitter.json), KB | — | 497 [497–497] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T19:20:27+00:00

Parse: `count(*) … WHERE doc::json IS NOT NULL` over a text column;
output: `sum(length(doc::text))`; a field: `sum(length(doc -> 'user' ->>
'screen_name'))` (tweets), `doc ->> 'start'` (performances), `doc ->
'properties' ->> 'name'` (features); a path: `count(*) … WHERE doc @?
'$.entities.hashtags[*] ? (@.text starts with "a")'` (tweets),
`'$.seatCategories[*].areas[*] ? (@.areaId > 205705999)'`
(performances), `'$.geometry.coordinates[*][*] ? (@[0] < -70)'`
(features); a value: `sum(JSON_VALUE(doc, path RETURNING bigint))` of
`'$.user.followers_count'` (tweets), `'$.start'` (performances),
`'$.geometry.coordinates.size()'` (features); a table: `count(*),
sum(<a column>)` over `j, JSON_TABLE(j.doc, <rows> COLUMNS (…))` (a
tweet's hashtags' lengths, a performance's seat areas' ids, a feature's
points west of 70°W).  `JSON_TABLE`'s rows are made on the workers, each
document's call beside the others' (PLAN.md §M14.15 J3c) — but the
features' four rows now run one after another, threads sized as for
cheap lookups: 292 ms against 103 in the F1-end run (issue #31).

Indexes on JSON (`bash bench/all.sh json-index`; J4,
`bench/json/index.py`): 200,000 made-up events (`{"id", "user": {"name",
"tier"}, "kind", "tags": […], "score"[, "rare"]}`), `count(*)` of each
condition, a full scan against the index (each count asserted equal with
and without the index, and to PostgreSQL's).  PostgreSQL timed by
`psql`'s `\timing` over its Unix socket; nucleus a server, timed by the
client over TCP — for a lookup of one row that is mostly the round trip:

| json-index | nucleus (s) | postgresql (s) |
|---|---:|---:|
| id, no index | 0.007 [0.007–0.007] ±3% | 0.010 [0.010–0.010] ±3% |
| id, indexed | 0.000106 [0.000103–0.000109] ±30% ⚠ | 3.5e-05 [3.4e-05–3.8e-05] ±22% ⚠ |
| score, no index | 0.014 [0.014–0.014] ±3% | 0.014 [0.014–0.014] ±2% |
| score, indexed | 0.00021 [0.000208–0.000217] ±14% ⚠ | 0.000104 [0.000103–0.000108] ±9% |
| user, no index | 0.008 [0.008–0.008] ±3% | 0.013 [0.013–0.013] ±2% |
| user, indexed | 0.00013 [0.000129–0.000132] ±7% | 7e-05 [6.8e-05–7.3e-05] ±16% ⚠ |
| kind+tag, no index | 0.007 [0.006–0.007] ±27% ⚠ | 0.010 [0.010–0.010] ±2% |
| kind+tag, indexed | 0.001 [0.001–0.001] ±3% | 0.001 [0.001–0.001] ±2% |
| rare, no index | 0.005 [0.005–0.005] ±5% | 0.007 [0.006–0.007] ±3% |
| rare, indexed | 0.000227 [0.000226–0.000229] ±3% | 0.007 [0.006–0.007] ±5% |
| build id index | 0.062 [0.062–0.064] ±5% | 0.041 [0.041–0.042] ±2% |
| build score index | 0.058 [0.057–0.060] ±3% | 0.039 [0.037–0.039] ±2% |
| build containment index | 0.226 [0.221–0.231] ±5% | 0.264 [0.263–0.265] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T19:35:59+00:00

`jsonb_path_ops` cannot serve `?` (PostgreSQL scans for "rare"); the
`json` index can.  The `json` index builds on the workers (§M14.33
S18), 226 ms against the GIN index's 264; PostgreSQL builds the B-tree
expression indexes 1.5× faster (2.1–2.3× in the F1-end run; issue #9).
A count over an index's range reads no row (§M14.33 S17); what is left
of the indexed lookups' gap, and of score's count, is mostly the
clients' (nucleus's Python driver over TCP against psql; the statement
itself 5 µs); kind+tag's 2,000 rows found by containment are 1.23
against 1.16 ms (1.7 against 1.0 in the F1-end run; issue #10).

JSON Schema checks (`bash bench/all.sh json-schema`; J5,
`bench/json/src/bin/schema.rs`): 100,000 made-up tool calls, one in ten
not fitting, against a schema with `$ref`, `enum`, `pattern`, `anyOf`,
`uniqueItems` and bounds; each document parsed already, against the
`jsonschema` crate 0.61 ("compiled, kept": the check by a schema
compiled once and held, as a `CHECK` uses it):

| json-schema | nucleus | jsonschema |
|---|---:|---:|
| fits (a document), ns | 273 [273–274] ±0% | 131 [128–141] ±4% |
| errors (a document), ns | 391 [390–392] ±0% | 213 [212–216] ±1% |
| compile (the schema), µs | 17.2 [16.9–17.5] ±1% | 22.2 [22.0–22.3] ±1% |
| compiled, kept, ns | 185 [181–190] ±2% | — |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:38:08+00:00

In SQL (`bash bench/all.sh json-schema-pg`; `bench/json/schema.py`,
90,000 rows): `INSERT … SELECT` into a table with `CHECK
(json_matches_schema(args, '…'))` against one without, `count(*)`, and
`count(*) … WHERE json_matches_schema(…)` and the sum of
`json_schema_errors`' counts:

| json-schema-pg | nucleus (s) |
|---|---:|
| load without a check | 1.87 [1.85–1.90] ±2% |
| load with the CHECK | 1.99 [1.97–1.99] ±1% |
| count(*) | 0.000846 [0.000829–0.000854] ±3% |
| count matching | 0.010 [0.009–0.010] ±5% |
| sum of errors | 0.011 [0.010–0.011] ±3% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:38:19+00:00

**The form against BSON and `jsonb`** (`bash bench/all.sh json-forms
json-forms-pg`; `bench/json/src/bin/forms.rs`, `bench/json/forms.py`,
PLAN.md §M15 D1): a user's document as applications keep one — profile
fields, an address, preferences, orders, a text; the large kind 80 more
fields and a history — of ~1 KB and ~16 KB, fields in the order
written.  In the process, nucleus's `json` form (keys sorted, a key
found by binary search) against BSON's raw document (the `bson` crate:
fields in the order written, each found by walking those before it) —
a field of the top object, the second written, the middle one and the
last; a path three deep; the whole document out as JSON text (BSON's
through the crate's relaxed Extended JSON):

| json-forms | text | nucleus | bson |
|---|---:|---:|---:|
| size (1 KB), B | 860 [860–860] ±0% | 787 [787–787] ±0% | 917 [917–917] ±0% |
| second field (1 KB), ns | — | 26.3 [26.3–29.5] ±5% | 37.9 [37.9–38.2] ±0% |
| middle field (1 KB), ns | — | 33.8 [33.6–33.8] ±0% | 107 [107–112] ±2% |
| last field (1 KB), ns | — | 27.1 [27.1–27.2] ±0% | 212 [212–214] ±0% |
| path address.geo.lat (1 KB), ns | — | 100 [99.8–100] ±0% | 268 [268–269] ±0% |
| whole document as text (1 KB), ns | — | 1,311 [1,311–1,314] ±0% | 8,797 [8,774–8,825] ±0% |
| size (16 KB), B | 16,017 [16,017–16,017] ±0% | 13,898 [13,898–13,898] ±0% | 18,592 [18,592–18,592] ±0% |
| second field (16 KB), ns | — | 43.4 [43.3–43.4] ±0% | 39.1 [39.1–40.5] ±2% |
| middle field (16 KB), ns | — | 43.7 [43.6–44.5] ±1% | 801 [794–801] ±0% |
| last field (16 KB), ns | — | 36.3 [36.2–36.4] ±0% | 1,601 [1,599–1,606] ±0% |
| path address.geo.lat (16 KB), ns | — | 103 [103–103] ±0% | 266 [266–281] ±3% |
| whole document as text (16 KB), ns | — | 31,931 [31,889–32,208] ±0% | 196,542 [191,836–197,738] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:39:42+00:00

A key costs the same wherever it was written; BSON's walk grows with
the position — its best case, the second field of 80-odd, 1.11× faster
than the binary search.  The form is the smallest of the three.

In SQL, against PostgreSQL 18's `jsonb` on the same documents, 100,000
of 1 KB and 10,000 of 16 KB: `sum(length(doc ->> k))` for each field,
`sum(length(doc -> 'address' -> 'geo' ->> 'lat'))`, and
`sum(length(doc::text))`; `jsonb`'s size is `pg_column_size`, TOAST's
compression past ~2 KB included (nucleus's form is stored as it is):

| json-forms-pg | nucleus | postgresql |
|---|---:|---:|
| second field (1 KB), ms | 10.3 [10.2–10.5] ±3% | 12.2 [12.1–12.2] ±3% |
| middle field (1 KB), ms | 10.3 [10.1–10.3] ±3% | 12.3 [12.2–12.4] ±15% ⚠ |
| last field (1 KB), ms | 10.0 [9.90–10.1] ±3% | 11.9 [11.8–12.0] ±3% |
| path address.geo.lat (1 KB), ms | 11.7 [11.6–11.7] ±2% | 13.8 [13.8–13.9] ±2% |
| whole document as text (1 KB), ms | 39.4 [39.3–39.6] ±2% | 88.2 [88.1–88.3] ±1% |
| size a document (1 KB), B | — | 1,085 [1,085–1,085] ±0% |
| second field (16 KB), ms | 107 [106–110] ±6% | 198 [198–198] ±3% |
| middle field (16 KB), ms | 111 [109–113] ±5% | 199 [199–200] ±2% |
| last field (16 KB), ms | 114 [111–115] ±6% | 198 [198–198] ±2% |
| path address.geo.lat (16 KB), ms | 113 [111–116] ±6% | 200 [199–200] ±3% |
| whole document as text (16 KB), ms | 538 [535–539] ±1% | 934 [933–934] ±1% |
| size a document (16 KB), B | — | 8,923 [8,923–8,923] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — postgresql 18.7 (Homebrew) — nucleus 9842ac249+changes — 2026-12-05T19:40:12+00:00

Fields and paths 0.84–0.85× `jsonb`'s time on 1 KB documents and about
half on 16 KB ones (`jsonb` decompresses them first); the whole text
0.45× and 0.58×.  The chain of `->` is one walk (DOCS.md §8.31,
operators); as three calls copying the values between, it was 1.11×
PostgreSQL's.  `jsonb` stores the 16 KB documents in 8.9 KB, compressed;
nucleus's form takes 13.9 KB.

## Upserts

PLAN.md §M15 D2: `INSERT … ON CONFLICT` (`bash bench/all.sh upsert`;
`bench/upsert.py`).  A table `t (id int PRIMARY KEY, n int, tag text
UNIQUE)` of 200,000 rows; each statement offers 200,000 rows, half of
them there already — `DO UPDATE SET n = t.n + excluded.n` by the key,
`DO NOTHING`, `DO UPDATE` by the unique `tag` — against a plain `INSERT
… SELECT` of as many new rows; each on a table loaded afresh.  nucleus as
a server (its Python client's clock), PostgreSQL 18 native and tuned
(`\timing`):

| upsert | nucleus (s) | postgresql (s) |
|---|---:|---:|
| insert | 0.375 [0.374–0.376] ±2% | 0.548 [0.498–0.556] ±16% ⚠ |
| do update | 0.490 [0.489–0.492] ±2% | 0.689 [0.680–0.699] ±8% |
| do nothing | 0.324 [0.324–0.325] ±1% | 0.320 [0.318–0.321] ±4% |
| by tag | 0.560 [0.558–0.564] ±9% | 0.730 [0.728–0.733] ±4% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T19:49:57+00:00

`DO UPDATE` 0.71× PostgreSQL's time, by the secondary key 0.77×; `DO
NOTHING` 1.01× (the intervals overlap) — PostgreSQL skips a taken row
without writing, as nucleus does, and both pay a lookup a row; nucleus's
is a descent of the tree for each (half the conflict path's time).

## Multi-valued indexes

PLAN.md §M15 D5: an index entry per array element (`bash bench/all.sh
multikey`; `bench/multikey.py`).  200,000 documents `{"_id", "tags": [3
of 1,000], "items": [3 × {"sku": one of 5,000, "qty": 0–999}]}`, loaded
with the indexes there (`load`); then 100 lookups a case, a different
value each: `tag` — `doc @> '{"tags": ["t…"]}'`, about 600 documents;
`sku` — `doc @> '{"items": [{"sku": "s…"}]}'`, about 120; `qty range` —
`doc @? 'strict $.items[*] ? (@.qty > n)'`, about 1,800.  nucleus a
collection with `tags[*]`, `items[*].sku`, `items[*].qty` indexes, as a
server (its Python client, a round trip a lookup); PostgreSQL 18 native
and tuned, one GIN index (`jsonb_path_ops`; it serves no range, so
`qty range` is its full scan), `\timing`; MongoDB 8 (`mongo:8` in Docker, its multikey indexes on
the three fields, mongosh inside the container, its clock):

| multikey | nucleus (s) | nucleus filter (s) | postgresql (s) | mongodb (s) |
|---|---:|---:|---:|---:|
| load | 2.94 [2.92–2.98] ±1% | 2.92 [2.89–2.97] ±1% | 1.97 [1.91–2.01] ±2% | 3.73 [3.54–3.83] ±3% |
| tag | 0.017 [0.016–0.048] ±59% ⚠ | 0.083 [0.082–0.129] ±22% ⚠ | 0.041 [0.036–0.053] ±17% ⚠ | 0.047 [0.047–0.054] ±6% |
| sku | 0.007 [0.007–0.048] ±121% ⚠ | 0.023 [0.023–0.082] ±75% ⚠ | 0.018 [0.017–0.019] ±5% | 0.042 [0.041–0.049] ±8% |
| qty range | 0.179 [0.179–0.179] ±0% | 1.34 [1.33–1.35] ±1% | 2.90 [2.89–2.90] ±0% | 0.130 [0.125–0.144] ±6% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9b142eb3 — 2026-12-12 (`bench/multikey.py` alone; ⚠: a run's first pass cold)

`nucleus filter` (§M16 Q1, Q2): the same lookups as filter documents —
`doc @? json_filter('{"tags": "t…"}')`, `{"items.sku": "s…"}`,
`{"items.qty": {"$gt": n}}`, MongoDB's own — over path indexes on
`tags`, `items.sku`, `items.qty` (the values lax mode finds there): the
same lookup as the explicit `[*]` indexes', within a tenth.

A lookup 3.4× PostgreSQL's time by a tag, 2.1× by a sku; a range 0.79×
(PostgreSQL has no index for it), 21× MongoDB's (its index answers the
range; nucleus keeps the condition and checks it again on each row).
MongoDB needs about 1.5 GB free in Docker's VM: with less, mongosh is
killed (`137`).  Where nucleus's time goes: the row behind each entry
fetched by its primary key, about 0.9 µs a row (the cost of any
secondary index), and a path's re-check, about 1.5 µs a row —
gh #22.

## Write amplification

Bytes written to disk per byte of rows inserted (`bash bench/all.sh
wamp`; PLAN.md §M14.28, `bench/wamp/wamp.py`): rows of a `bigint` key
and 100 bytes of text (108 bytes); a phase counts once its pages are
durable — the server killed after it and restarted, recovery replaying
the WAL and checkpointing —, the bytes the server processes wrote
(macOS's `proc_pid_rusage`), APFS; nucleus with its default 128 MiB page
cache and a checkpoint every GiB of WAL.  Ten million rows loaded a
million a transaction, keys in order and random; then 100,000 rows one
a transaction (keys after the table's, and random among its keys), and
100 a transaction; the steady state, 5,000,000 rows 100 a transaction
into the random table; then a million of its rows updated and a million
deleted, 100 a transaction.  The recovery is the restart's after the
kill (the WAL since the last checkpoint replayed):

| wamp | nucleus |
|---|---:|
| bulk, 1M rows a transaction, keys in order: write amplification, x | 3.79 [3.79–3.79] ±0% |
| bulk, 1M rows a transaction, keys in order: time, s | 7.50 [7.48–7.85] ±3% |
| bulk, 1M rows a transaction, keys in order: files, MiB | 1,610 [1,610–1,610] ±0% |
| bulk, 1M rows a transaction, keys in order: space amplification, x | 1.56 [1.56–1.56] ±0% |
| bulk, 1M rows a transaction, keys in order: recovery, s | 0.445 [0.439–0.449] ±1% |
| bulk, 1M rows a transaction, random keys: write amplification, x | 5.77 [5.77–5.77] ±0% |
| bulk, 1M rows a transaction, random keys: time, s | 68.5 [68.0–73.1] ±4% |
| bulk, 1M rows a transaction, random keys: files, MiB | 5,071 [5,071–5,071] ±0% |
| bulk, 1M rows a transaction, random keys: space amplification, x | 2.46 [2.46–2.46] ±0% |
| bulk, 1M rows a transaction, random keys: recovery, s | 3.53 [3.41–3.62] ±3% |
| a row a transaction, keys in order: write amplification, x | 151 [151–151] ±0% |
| a row a transaction, keys in order: time, s | 17.4 [17.0–17.5] ±2% |
| a row a transaction, keys in order: files, MiB | 5,032 [5,032–5,032] ±0% |
| a row a transaction, keys in order: space amplification, x | 2.43 [2.43–2.43] ±0% |
| a row a transaction, keys in order: recovery, s | 0.226 [0.223–0.226] ±1% |
| a row a transaction, random keys: write amplification, x | 216 [216–216] ±0% |
| a row a transaction, random keys: time, s | 18.2 [18.2–18.4] ±1% |
| a row a transaction, random keys: files, MiB | 5,034 [5,034–5,034] ±0% |
| a row a transaction, random keys: space amplification, x | 2.42 [2.42–2.42] ±0% |
| a row a transaction, random keys: recovery, s | 1.32 [1.31–1.43] ±5% |
| 100 rows a transaction, random keys: write amplification, x | 68.5 [68.5–68.5] ±0% |
| 100 rows a transaction, random keys: time, s | 4.06 [4.02–4.07] ±1% |
| 100 rows a transaction, random keys: files, MiB | 5,031 [5,031–5,031] ±0% |
| 100 rows a transaction, random keys: space amplification, x | 2.41 [2.41–2.41] ±0% |
| 100 rows a transaction, random keys: recovery, s | 1.20 [1.20–1.32] ±6% |
| 100 rows a transaction, random keys, 5M rows: write amplification, x | 73.9 [73.9–75.1] ±1% |
| 100 rows a transaction, random keys, 5M rows: time, s | 608 [606–614] ±1% |
| 100 rows a transaction, random keys, 5M rows: files, MiB | 6,762 [6,698–6,765] ±1% |
| 100 rows a transaction, random keys, 5M rows: space amplification, x | 2.59 [2.57–2.60] ±1% |
| 100 rows a transaction, random keys, 5M rows: recovery, s | 33.8 [29.5–34.1] ±8% |
| 100 rows a transaction, updates: write amplification, x | 78.5 [78.2–79.0] ±1% |
| 100 rows a transaction, updates: time, s | 114 [113–114] ±0% |
| 100 rows a transaction, updates: files, MiB | 7,527 [7,527–7,530] ±0% |
| 100 rows a transaction, updates: space amplification, x | 2.89 [2.89–2.89] ±0% |
| 100 rows a transaction, updates: recovery, s | 16.9 [16.8–20.3] ±11% ⚠ |
| 100 rows a transaction, deletes: write amplification, x | 98.8 [97.4–105] ±4% |
| 100 rows a transaction, deletes: time, s | 131 [130–131] ±1% |
| 100 rows a transaction, deletes: files, MiB | 7,725 [7,725–7,734] ±0% |
| 100 rows a transaction, deletes: space amplification, x | 3.09 [3.09–3.09] ±0% |
| 100 rows a transaction, deletes: recovery, s | 12.8 [9.90–35.3] ±72% ⚠ |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T23:25:10+00:00

A commit costs ~16 KiB on APFS whatever the WAL does — APFS writes a
changed block elsewhere, so an overwrite costs as much as an append
there (§M14.28 L0).  Random keys among ten million rows put each row in
a leaf the 128 MiB cache rarely holds, so nearly every row costs a page
written when it is evicted or checkpointed: 8 KiB for 108 bytes.  That
is the B+tree's cost an LSM tree's runs avoid (§M14.28 L2–L5).  The
comparison with PostgreSQL and the runs on ext4 have no step yet
(PLAN.md §M14.28's study).

**An LSM table beside the B+tree** (`bash bench/all.sh wamp-lsm`;
`wamp.py --engine=lsm`, the same phases, a database and a port of their
own).  The text is one letter repeated, which the LSM tree's LZ4 runs
shrink to almost nothing — hence space amplification below 1:

| wamp-lsm | nucleus lsm |
|---|---:|
| bulk, 1M rows a transaction, keys in order: write amplification, x | 2.40 [2.40–2.41] ±0% |
| bulk, 1M rows a transaction, keys in order: time, s | 6.80 [6.80–6.81] ±0% |
| bulk, 1M rows a transaction, keys in order: files, MiB | 188 [188–188] ±0% |
| bulk, 1M rows a transaction, keys in order: space amplification, x | 0.183 [0.183–0.183] ±0% |
| bulk, 1M rows a transaction, keys in order: recovery, s | 0.436 [0.428–0.449] ±2% |
| bulk, 1M rows a transaction, random keys: write amplification, x | 2.54 [2.54–2.54] ±0% |
| bulk, 1M rows a transaction, random keys: time, s | 39.4 [39.2–39.8] ±1% |
| bulk, 1M rows a transaction, random keys: files, MiB | 404 [404–404] ±0% |
| bulk, 1M rows a transaction, random keys: space amplification, x | 0.196 [0.196–0.196] ±0% |
| bulk, 1M rows a transaction, random keys: recovery, s | 0.763 [0.763–0.774] ±1% |
| a row a transaction, keys in order: write amplification, x | 149 [149–149] ±0% |
| a row a transaction, keys in order: time, s | 14.8 [14.7–15.4] ±3% |
| a row a transaction, keys in order: files, MiB | 367 [367–367] ±0% |
| a row a transaction, keys in order: space amplification, x | 0.177 [0.177–0.177] ±0% |
| a row a transaction, keys in order: recovery, s | 0.337 [0.328–0.338] ±2% |
| a row a transaction, random keys: write amplification, x | 150 [150–150] ±0% |
| a row a transaction, random keys: time, s | 15.9 [15.6–16.0] ±1% |
| a row a transaction, random keys: files, MiB | 371 [371–371] ±0% |
| a row a transaction, random keys: space amplification, x | 0.178 [0.178–0.178] ±0% |
| a row a transaction, random keys: recovery, s | 0.337 [0.337–0.338] ±0% |
| 100 rows a transaction, random keys: write amplification, x | 2.89 [2.89–2.90] ±0% |
| 100 rows a transaction, random keys: time, s | 3.11 [3.08–3.14] ±1% |
| 100 rows a transaction, random keys: files, MiB | 370 [370–370] ±0% |
| 100 rows a transaction, random keys: space amplification, x | 0.177 [0.177–0.177] ±0% |
| 100 rows a transaction, random keys: recovery, s | 0.226 [0.222–0.227] ±1% |
| 100 rows a transaction, random keys, 5M rows: write amplification, x | 2.80 [2.80–2.81] ±0% |
| 100 rows a transaction, random keys, 5M rows: time, s | 167 [166–168] ±0% |
| 100 rows a transaction, random keys, 5M rows: files, MiB | 475 [475–475] ±0% |
| 100 rows a transaction, random keys, 5M rows: space amplification, x | 0.182 [0.182–0.182] ±0% |
| 100 rows a transaction, random keys, 5M rows: recovery, s | 3.37 [3.37–3.40] ±1% |
| 100 rows a transaction, updates: write amplification, x | 2.84 [2.84–2.84] ±0% |
| 100 rows a transaction, updates: time, s | 45.3 [45.1–45.3] ±0% |
| 100 rows a transaction, updates: files, MiB | 494 [494–494] ±0% |
| 100 rows a transaction, updates: space amplification, x | 0.189 [0.189–0.189] ±0% |
| 100 rows a transaction, updates: recovery, s | 0.661 [0.654–0.666] ±1% |
| 100 rows a transaction, deletes: write amplification, x | 1.80 [1.80–1.81] ±0% |
| 100 rows a transaction, deletes: time, s | 38.8 [38.8–38.9] ±0% |
| 100 rows a transaction, deletes: files, MiB | 509 [509–509] ±0% |
| 100 rows a transaction, deletes: space amplification, x | 0.203 [0.203–0.203] ±0% |
| 100 rows a transaction, deletes: recovery, s | 0.553 [0.547–0.562] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-06T00:22:51+00:00

With `--values=random` (100 random hex digits, which LZ4 cannot shrink)
one run each (PLAN.md §M14.28 L5):

| phase, random values | write amplification B+tree / LSM | time, s | restart, s | space amplification |
|---|---:|---:|---:|---:|
| bulk, keys in order | 3.35 / 3.65 | 54 / 54 | 0.95 / 2.52 | 1.51 / 1.14 |
| bulk, random keys | 5.71 / 3.87 | 117 / 97 | 19.2 / 4.1 | 2.26 / 1.16 |
| a row a transaction, keys in order | 153 / 151 | 23 / 22 | 1.5 / 0.3 | 2.22 / 1.13 |
| a row a transaction, random keys | 216 / 151 | 22 / 20 | 2.4 / 0.4 | 2.21 / 1.13 |
| 100 rows a transaction, random keys | 77 / 4.05 | 5.4 / 4.6 | 2.7 / 0.2 | 2.20 / 1.13 |
| steady state, 5M rows | 79 / 4.05 | 725 / 246 | 134 / 8.3 | 3.12 / 1.13 |
| 1M updates | 128 / 4.08 | 157 / 64 | 111 / 1.4 | 3.11 / 1.18 |
| 1M deletes | 126 / 2.05 | 151 / 48 | 115 / 0.8 | 3.24 / 1.24 |

The B+tree's restart after the steady state replays up to a GiB of WAL
of random keys: applied sorted by key (issue #14) it takes 34 s, against
the LSM table's 3.4 s — in the F1-end run, through its 128 MiB cache in
the WAL's order, a page read and written back for nearly every row,
923 s, its recovery writing ~35 GiB.  (The servers are killed after
each phase: a stop request would checkpoint, and the restart replay
nothing.)

**YCSB** (`bash bench/all.sh ycsb`; `crates/sql/tests/ycsb.rs`, PLAN.md
§M14.28 L5): a million rows of a `bigint` key and 100 bytes of text,
then 200,000 operations of each workload, keys by YCSB's scrambled
Zipfian (θ = 0.99), each a statement in a transaction of its own, one
client, in the process:

| ycsb | nucleus |
|---|---:|
| btree: load 1000000 rows, s | 0.692 [0.688–0.697] ±1% |
| btree: workload A, ops/s | 11,007 [10,924–11,063] ±2% |
| btree: workload A, read p50, µs | 14.0 [14.0–14.0] ±0% |
| btree: workload A, read p99, µs | 22.6 [22.3–22.9] ±3% |
| btree: workload A, update p50, µs | 161 [160–162] ±2% |
| btree: workload A, update p99, µs | 263 [257–286] ±16% ⚠ |
| btree: workload B, ops/s | 37,031 [35,727–37,408] ±9% |
| btree: workload B, read p50, µs | 11.9 [11.8–12.0] ±3% |
| btree: workload B, read p99, µs | 21.4 [20.7–22.0] ±10% ⚠ |
| btree: workload B, update p50, µs | 308 [304–312] ±18% ⚠ |
| btree: workload B, update p99, µs | 518 [463–566] ±22% ⚠ |
| btree: workload E, ops/s | 18,387 [18,215–18,544] ±3% |
| btree: workload E, scan p50, µs | 25.7 [25.5–26.0] ±2% |
| btree: workload E, scan p99, µs | 52.8 [52.0–53.9] ±3% |
| btree: workload E, insert p50, µs | 528 [522–539] ±6% |
| btree: workload E, insert p99, µs | 694 [683–706] ±6% |
| lsm: load 1000000 rows, s | 0.659 [0.656–0.659] ±1% |
| lsm: workload A, ops/s | 11,900 [11,641–11,958] ±2% |
| lsm: workload A, read p50, µs | 15.1 [15.0–15.2] ±1% |
| lsm: workload A, read p99, µs | 22.9 [22.7–23.8] ±3% |
| lsm: workload A, update p50, µs | 142 [142–144] ±1% |
| lsm: workload A, update p99, µs | 276 [253–282] ±20% ⚠ |
| lsm: workload B, ops/s | 36,329 [33,586–36,782] ±8% |
| lsm: workload B, read p50, µs | 13.0 [12.9–13.2] ±2% |
| lsm: workload B, read p99, µs | 17.7 [17.3–18.4] ±16% ⚠ |
| lsm: workload B, update p50, µs | 296 [295–322] ±7% |
| lsm: workload B, update p99, µs | 568 [544–624] ±28% ⚠ |
| lsm: workload E, ops/s | 17,331 [16,998–17,527] ±2% |
| lsm: workload E, scan p50, µs | 28.8 [28.7–29.3] ±2% |
| lsm: workload E, scan p99, µs | 56.8 [56.1–57.6] ±2% |
| lsm: workload E, insert p50, µs | 514 [511–516] ±3% |
| lsm: workload E, insert p99, µs | 695 [686–770] ±13% ⚠ |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T21:29:48+00:00

A write there takes ~140–530 µs at the median, the device's: a barrier `fsync` after
a millisecond idle costs ~640–770 µs on this SSD, back to back ~200 µs.

## Time travel

The cost of recording each commit's time (`bash bench/all.sh history`;
§M14.14, `crates/kv/examples/bench.rs` with `NUCLEUS_HISTORY=3600`
against none, and `bench/inserts.py` — one-row `INSERT`s from eight
sessions — against a server with `--history 1h`; `snapshot_at`: a time
to its commit, ~3,000 recorded):

| history | no history (/s) | history (/s) |
|---|---:|---:|
| single-row commits | 7,178 [6,839–7,590] ±22% ⚠ | 7,051 [6,616–7,692] ±7% |
| rows in 500-row commits | 1,459,029 [1,444,032–1,465,363] ±4% | 1,474,164 [1,332,225–1,476,372] ±4% |
| group commit, 8 threads | 21,730 [21,373–22,111] ±3% | 22,049 [21,446–22,279] ±1% |
| point reads | 1,929,236 [1,824,073–1,938,732] ±5% | 1,927,716 [1,794,266–1,943,354] ±3% |
| full scan | 8,528,020 [8,498,992–8,618,766] ±2% | 8,654,220 [8,399,620–8,689,997] ±1% |
| snapshot_at | — | 223,201 [223,024–226,095] ±1% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T21:47:48+00:00

| history-sql | no history (/s) | history (/s) |
|---|---:|---:|
| one-row INSERTs, 8 sessions | 15,429 [14,885–15,716] ±2% | 15,545 [15,181–15,783] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus — nucleus 9842ac249+changes — 2026-12-05T21:48:02+00:00

Within the runs' spread: the times are deferred puts, in the tree in
bulk (DOCS.md §4.5).

## Branches

`bash bench/all.sh branches` (PLAN.md §M14.13 B5,
`crates/kv/examples/branches.rs`): real files, rows of a 16-byte key and
a 100-byte value, a 256 MiB cache, an hour of history; "in use" the data
file's pages in use, the branches' together; "+space" what making the
branch took; "as of" a read of the branch as it was 10,000 rows'
changes ago; then a branch of the 4,000,000 rows with rows changed on it
— together (adjacent keys) or spread (one a leaf, up to every leaf) —
and dropped, "freed" what the drop gave back:

| branches | nucleus |
|---|---:|
| 100000 rows: in use, MiB | 14.1 [14.1–14.1] ±0% |
| 100000 rows: create, ms | 1.86 [1.56–2.14] ±16% ⚠ |
| 100000 rows: +space, MiB | 0.008 [0.008–0.008] ±0% |
| 100000 rows: drop, ms | 1.88 [1.77–1.97] ±15% ⚠ |
| 100000 rows: as of 10k commits before, ms | 33.1 [32.1–34.4] ±7% |
| 100000 rows: reset, ms | 8.15 [7.83–9.63] ±9% |
| 1000000 rows: in use, MiB | 141 [141–141] ±0% |
| 1000000 rows: create, ms | 5.06 [4.71–6.23] ±13% ⚠ |
| 1000000 rows: +space, MiB | 0.000 [0.000–0.000] ±0% |
| 1000000 rows: drop, ms | 1.57 [1.45–1.90] ±16% ⚠ |
| 1000000 rows: as of 10k commits before, ms | 244 [239–250] ±3% |
| 1000000 rows: reset, ms | 35.6 [33.9–37.4] ±5% |
| 4000000 rows: in use, MiB | 562 [562–562] ±0% |
| 4000000 rows: create, ms | 7.39 [4.52–8.92] ±31% ⚠ |
| 4000000 rows: +space, MiB | 0.000 [0.000–0.000] ±0% |
| 4000000 rows: drop, ms | 1.69 [1.04–2.32] ±35% ⚠ |
| 4000000 rows: as of 10k commits before, ms | 898 [881–909] ±2% |
| 4000000 rows: reset, ms | 149 [144–152] ±3% |
| 1000 changed, together: +space, MiB | 0.312 [0.312–0.312] ±0% |
| 1000 changed, together: drop, ms | 2.41 [2.11–2.92] ±14% ⚠ |
| 1000 changed, together: freed, MiB | 0.312 [0.312–0.312] ±0% |
| 100000 changed, together: +space, MiB | 28.1 [28.1–28.1] ±0% |
| 100000 changed, together: drop, ms | 15.3 [14.7–15.9] ±4% |
| 100000 changed, together: freed, MiB | 28.1 [28.1–28.1] ±0% |
| 1000 changed, spread: +space, MiB | 11.3 [11.3–11.3] ±0% |
| 1000 changed, spread: drop, ms | 153 [147–154] ±3% |
| 1000 changed, spread: freed, MiB | 11.3 [11.3–11.3] ±0% |
| 10000 changed, spread: +space, MiB | 82.7 [82.7–82.7] ±0% |
| 10000 changed, spread: drop, ms | 167 [164–169] ±2% |
| 10000 changed, spread: freed, MiB | 82.7 [82.7–82.7] ±0% |
| 100000 changed, spread: +space, MiB | 565 [565–565] ±0% |
| 100000 changed, spread: drop, ms | 299 [297–305] ±2% |
| 100000 changed, spread: freed, MiB | 565 [565–565] ±0% |
| 1000000 changed, spread: +space, MiB | 1,124 [1,124–1,124] ±0% |
| 1000000 changed, spread: drop, ms | 483 [481–493] ±1% |
| 1000000 changed, spread: freed, MiB | 1,123 [1,123–1,123] ±0% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T21:49:48+00:00

Making a branch is a checkpoint, whatever the size, and takes no page.
`AS OF` is a pass over the branch's entries (DOCS.md §5.2): about
200 ns an entry.  The reset is of that branch, so it drops what its
roll-back changed.  The space a changed branch takes is the pages it
copied — a row's leaf and the internal nodes above it, the old versions
kept with the history — and the drop gives all of it back.  The drop's
time follows the internal nodes copied rather than the rows: it reads
each copied node's children for their births, the ones not copied too,
so changes spread over the table read up to its leaf level once.

## Live queries

`bash bench/all.sh live` (PLAN.md §M16.6 S5, `bench/live.py`): a table
`t (id int PRIMARY KEY, g int, n int, v text)` of 10,000 rows, `g` =
`id % 100`; each commit updates one row of `g = 7` (`v`, and `n` by one).
"Delivered (n)" is from the `UPDATE` sent to the last of n subscribers
(each its own connection, waiting in `CHANGES … WAIT`) holding its
batch; "commit" the same `UPDATE` with no subscriber; "query" the query
run once after a commit — what each subscriber would pay to poll.  Per
commit, the median of 200 commits (50 for 100 subscribers), then of five
rounds; nucleus as a server, its Python client's clock, the subscribers
threads of one Python process; every kept result checked against the
query:

| live | nucleus (ms) |
|---|---:|
| commit | 1.11 [1.09–1.13] ±8% |
| filter: delivered (1) | 1.30 [1.28–1.31] ±7% |
| filter: delivered (10) | 1.75 [1.71–1.78] ±9% |
| filter: delivered (100) | 2.85 [2.84–2.87] ±1% |
| filter: query | 2.13 [1.98–2.17] ±10% |
| group: delivered (1) | 2.66 [2.61–2.69] ±6% |
| group: delivered (10) | 2.46 [2.43–2.47] ±5% |
| group: delivered (100) | 3.44 [3.42–3.47] ±2% |
| group: query | 2.20 [2.08–2.22] ±8% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T21:51:30+00:00

A subscriber to the filter has its batch 0.19 ms after the commit's own
time: the rows the commit wrote, read by key, not the query.  The group
runs once a commit for all its subscribers (one subscriber's batch
comes later than ten's; not yet explained).  A hundred
subscribers cost 2.9 ms and 3.4 ms a commit, against 213 ms and 220 ms
for each to poll by running the query once.

## Sync

`bash bench/all.sh sync` (PLAN.md §M16.7 Y5, `bench/sync.py`): a server
(`--history 1h`) with `t (id int PRIMARY KEY, g int, n int, v text)` of
10,000 rows and an empty `w` of the same columns; a device, a database
in the Python process (the embedded edition), holding both as shapes
(`SELECT * FROM t`, `SELECT * FROM w`).  "Round" is a whole round
(`SYNC REQUEST` on the device, `SYNC $1` on the server, `SYNC APPLY $1`
on the device): with nothing to send (the median of 200), and after one
server commit that updated 1,000 of `t`'s rows (of 5).  "Inserts" is one
statement inserting 10,000 rows on the device, into a plain table and
into `w`, whose writes go into the outbox.  "Reconnect" is the rounds
until those 10,000 writes are answered (1,000 a request).  Each round of
five on a server and a device of its own; every result checked:

| sync | nucleus (ms) |
|---|---:|
| round, nothing to send | 4.12 [4.10–4.15] ±1% |
| round, 1,000 rows changed | 21.6 [21.5–21.7] ±2% |
| 10,000 inserts, a plain table | 15.2 [15.1–15.3] ±1% |
| 10,000 inserts, shape's table | 26.0 [25.8–26.1] ±1% |
| reconnect after 10,000 writes | 515 [511–517] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T22:00:08+00:00

The table is from before `sync_changes` (0.5.1): there a round with
nothing to send costs reading its shapes twice, now and `AS OF` the
device's position (10,000 rows: 4.1 ms).  Since then a connected device is
answered from the rows written since its position.  The server's part of a
round after one updated row, in the process (2026-12-28, the mean of 100
rounds, 5 of the whole; the shape 10,000 and 100,000 rows, and 100,000 of
a table of 1,000,000):

| server's part of a round | whole (ms) | by the keys written (ms) |
|---|---:|---:|
| 10,000 rows, 1 device | 4.11 | 0.031 |
| 10,000 rows, each of 100 devices | 3.84 | 0.031 |
| 100,000 rows, 1 device | 44.3 | 0.032 |
| 100,000 of 1,000,000 rows, 1 device | 131 | 0.032 |

A commit took 42 to 47 µs with one device followed and 60 to 83 µs with a
hundred.  Capturing writes into the outbox adds 1.1 µs a row
(26.0 against 15.2 ms).  A reconnect costs about 52 µs a write, all
told: the server's savepoint and statement for each, its answered row,
and the device's apply.  With the history kept, the versions of rows
written earlier stay in what the server reads: on one server, four
rounds of 15,000 writes each took the server's part of an idle round
from 3.7 to 5.3 ms.

## Replication

`bash bench/all.sh replication` (PLAN.md §M17.5 R7,
`bench/replication.py`): a primary and one replica, servers on this
machine over directories of their own, a table `t (id bigint PRIMARY
KEY, w int, v text)`; asynchronous replication, then synchronous
(`--sync-replicas 1`: a commit answered once the replica applied it
durably), each with a fresh pair.  "1 writer" is one client's 2,000
`INSERT`s one at a time (the median and the 99th percentile of their
times); "8 writers" eight clients inserting for 5 s, each its own
connection.  The replica's lag is read from its metrics every 50 ms
while the eight insert; "caught up" is from the writers' last answered
commit to the replica having it.  Each figure one value a run, five
runs; the replica's copy checked against the primary's after each mode:

| replication | nucleus |
|---|---:|
| async: commit, 1 writer (median), ms | 0.263 [0.258–0.277] ±9% |
| async: commit, 1 writer (p99), ms | 0.959 [0.783–1.08] ±23% ⚠ |
| async: commits/s, 8 writers, 1/s | 14,046 [13,895–14,103] ±1% |
| async: commit, 8 writers (median), ms | 0.547 [0.546–0.550] ±1% |
| async: commit, 8 writers (p99), ms | 1.05 [1.02–1.07] ±5% |
| async: replica lag, commits (median), commits | 0.000 [0.000–0.000] ±387% ⚠ |
| async: replica lag, commits (max), commits | 8.00 [7.00–9.00] ±23% ⚠ |
| async: replica lag, s (max), s | 0.014 [0.012–0.016] ±20% ⚠ |
| async: caught up after the load, ms | 28.1 [19.3–34.5] ±64% ⚠ |
| sync: commit, 1 writer (median), ms | 0.317 [0.314–0.327] ±3% |
| sync: commit, 1 writer (p99), ms | 1.22 [0.990–1.28] ±65% ⚠ |
| sync: commits/s, 8 writers, 1/s | 7,440 [7,387–7,515] ±1% |
| sync: commit, 8 writers (median), ms | 1.05 [1.04–1.05] ±1% |
| sync: commit, 8 writers (p99), ms | 1.57 [1.46–1.71] ±11% ⚠ |
| sync: replica lag, commits (median), commits | 0.000 [0.000–0.000] ±0% |
| sync: replica lag, commits (max), commits | 5.00 [3.00–5.00] ±40% ⚠ |
| sync: replica lag, s (max), s | 0.000543 [0.000513–0.000597] ±93% ⚠ |
| sync: caught up after the load, ms | 34.9 [25.6–41.1] ±50% ⚠ |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T22:01:01+00:00

A synchronous commit costs a round trip to the replica and its sync:
0.32 ms against 0.26 alone, 1.05 against 0.55 ms under eight writers,
whose commits share the replica's syncs (7,400 against 14,000 commits a
second).  The replica keeps up with the primary's group commit: under
eight asynchronous writers it is at most about 8 commits (14 ms)
behind, and has the last commit 28 ms after it was answered.  The tails
(p99, the lag's largest, "caught up") vary from run to run (⚠), as
tails do; the medians and rates hold within 4 %.

## Transactions across ranges

`cargo test --release -p nucleus-server --test txn_bench -- --ignored
--nocapture` (PLAN.md §M21 T8): three servers in one process on this
machine, on disk (each node's Raft log synced, the store's default
syncs), every range on all three; one writer at a time, so each figure
is a commit's latency, not contention's.  The median of 300, the
middle of three runs; the oracle and hybrid clocks within a few per
cent of each other (the oracle's shown):

| what | median |
|---|---:|
| one node's commit of one key (no cluster) | 0.11–0.18 ms |
| a timestamp from the cluster's source | 0.006 ms |
| one round of consensus: the replicated store's put | 0.70 ms |
| three puts at once on one range | 1.3 ms |
| a transaction writing one key (one-phase commit) | 0.68 ms |
| a transaction writing a key on each of two ranges, new keys (parallel commit) | 2.45 ms |
| … the same two keys each time | 6.9 ms |
| a transaction reading one key | 0.69 ms |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS 27.2 — nucleus cad930d9+changes — 2026-12-09

A transaction on one range costs one round of consensus, as the
replicated put does.  Across two ranges it is one round too (the
record and the intents sent at once) and its rest after the answer;
writing the same keys again meets that rest's intents and waits on
them by polling (issue #36).  A round costs two syncs a side where one
would do (the apply's, #35); a read-only transaction a round for its
read marks (#37).

## Queries on a cluster

`bench/tpch_cluster.py --sf 0.01 --out DIR`, then
`NUCLEUS_TPCH_DIR=DIR cargo test --release -p nucleus-server --test
dist_query_bench tpch -- --ignored --nocapture` (PLAN.md §M22 Q4): TPC-H's
22 queries, on one server on disk and on three servers in one process on
this machine (every range on all three, the keys cut into seven ranges),
each after `ANALYZE`; the median of three warm runs, every answer the
same on both.  The middle of three runs (their geometric means 58.0,
60.0 and 61.3 ms):

| query | one server | cluster | ratio |
|---|---:|---:|---:|
| Q1 | 2.36ms | 133.93ms | 56.7× |
| Q2 | 848.79µs | 81.44ms | 95.9× |
| Q3 | 2.36ms | 62.15ms | 26.3× |
| Q4 | 1.17ms | 48.00ms | 41.1× |
| Q5 | 2.46ms | 80.59ms | 32.8× |
| Q6 | 1.24ms | 92.96ms | 74.8× |
| Q7 | 2.32ms | 70.78ms | 30.5× |
| Q8 | 1.49ms | 30.40ms | 20.5× |
| Q9 | 4.77ms | 185.86ms | 38.9× |
| Q10 | 2.13ms | 69.56ms | 32.7× |
| Q11 | 871.00µs | 44.33ms | 50.9× |
| Q12 | 1.77ms | 124.58ms | 70.4× |
| Q13 | 1.52ms | 43.74ms | 28.7× |
| Q14 | 1.45ms | 127.20ms | 87.6× |
| Q15 | 1.40ms | 108.19ms | 77.2× |
| Q16 | 1.39ms | 40.49ms | 29.1× |
| Q17 | 289.17µs | 7.97ms | 27.6× |
| Q18 | 3.13ms | 195.81ms | 62.5× |
| Q19 | 712.12µs | 11.59ms | 16.3× |
| Q20 | 788.75µs | 23.50ms | 29.8× |
| Q21 | 3.11ms | 170.55ms | 54.8× |
| Q22 | 672.50µs | 19.56ms | 29.1× |

Geometric mean: one server 1.46 ms, the cluster 60.0 ms.

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS 27.2 — nucleus 02f39d48+changes — 2026-12-09

A scan, filter or aggregate is a request a range (its fragment run
there, §M22 Q1–Q2), a lookup join's reads — by the key, a prefix of it
or a secondary index — a request a range for a batch of rows (Q3), and
a statement's ranges are read together.  What is left is the cost of a
request: every read goes through the range's Raft log and is applied on
every replica, on the node's one host thread, its result written there
as the client's session's (#37).  So the ranges' spreading does not pay
yet: the bench's `count(*)` over 50,000 rows costs 33 ms on one range
and 58 ms on six.

## Fault tolerance

PLAN.md §M23 B6.  **In the simulator** (`cargo test --release -p
nucleus-raft --test sim balance_and_slow_nodes_measured -- --nocapture`;
simulated time, 10 ms ticks, disks syncing at once unless slowed):

| what | measured |
|---|---|
| two nodes join three (24 ranges, 3 voters each): replicas and leaderships even | 5.1 s — 12–17 replicas a node (two nodes share a region: as even as the spread lets), 4–6 leaderships |
| clients' operations, p50 / p99, healthy | 5 / 20 ms |
| … a node leading 2 of 8 ranges syncing in 80 ms, kept leading | 6 / 91 ms |
| … judged slow: its leaderships shed in | 0.2 s |
| … then | 5 / 12 ms |

**On real processes** (`NUCLEUS_JEPSEN_SECS=300 NUCLEUS_JEPSEN_SEED=12
cargo test --release -p nucleus-cli --test jepsen -- --nocapture`): five
servers on 127.0.0.1, twelve clients on hot keys through all of them,
one fault at a time held 1–4 s; for each fault, the longest time no
client's operation succeeded, from the fault to 10 s past its healing:

| fault | faults | median | longest |
|---|---:|---:|---:|
| a link slow (20–200 ms a chunk) | 15 | 0.18 s | 0.72 s |
| cut off from what comes in | 20 | 0.23 s | 1.4 s |
| paused (`SIGSTOP`) | 17 | 0.38 s | 3.8 s |
| killed, started again | 16 | 0.27 s | 5.1 s |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS 27.2.1 — nucleus cd2a6e83+changes — 2026-12-11

An election takes 100–200 ms.  A faulted node's transactions no longer
hold the hot keys until their records expire (2 s): a waiter asks the
coordinator's node and takes them for abandoned if it does not answer,
and a staging one whose writes are all there is found committed
(issue #41).  The longest pauses vary from run to run (paused: 2.4–3.8
s over three runs of the same seed; killed 1.4–5.1 s): what still holds
is a write forwarded to a paused leader (its answer may yet come, so it
is not sent again) and a killed node's restart.  A node killed and started again replays at
most 64 MiB of its range store's log (379 MiB at the peak, from 2 GiB
before; issue #40).

## Embedded editions

PLAN.md §M14.23.  Python's in the process and over TCP are under *Local
runs* above.  WebAssembly in Node, in memory (`bash bench/all.sh wasm`;
`bench/embedded/wasm.mjs`: an `INSERT … SELECT` of 200,000 rows, a
`GROUP BY` over them, a point query — one round trip into the engine,
the median of 1,000):

| wasm | nucleus |
|---|---:|
| INSERT … SELECT of 200000 rows, ms | 210 [209–212] ±1% |
| GROUP BY over them, ms | 26.8 [26.6–27.2] ±1% |
| a point query, µs | 26.1 [25.5–26.7] ±2% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus — nucleus 9842ac249+changes — 2026-12-05T22:04:33+00:00

In a browser (`bash bench/all.sh browser`; `drivers/js/test/browser.mjs`,
headless Chrome): the first answer after the page starts — the engine
fetched and compiled, the database opened from OPFS, three statements —
on a new profile's first visit, after a reload, with the engine left
open by the page, and after the browser restarted:

| browser | nucleus (ms) |
|---|---:|
| first answer, a new profile's first visit (cold) | 174 [173–179] ±1% |
| first answer, after a reload | 120 [116–121] ±2% |
| first answer, left open | 68.0 [66.0–70.0] ±2% |
| first answer, after a reload of a page that left it open | 69.0 [69.0–71.0] ±1% |
| first answer, after the browser restarted (cold) | 135 [133–143] ±3% |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS-27.2.1-arm64-arm-64bit-Mach-O — nucleus 9842ac249+changes — 2026-12-05T22:04:36+00:00

Sizes (LTO, one codegen unit, no model modules; the budget for phones
is 8 MiB on arm64, checked by both build scripts):

| Edition | Size |
|---------|------|
| Browser (`drivers/js/wasm/build.sh`) | 7.1 MB; 1.65 MB brotli |
| iOS arm64: what the engine adds to an app, linked and stripped (`drivers/swift/build-xcframework.sh`) | 7.0 MiB (7,359,552 B); 2.4 MB xz |
| Android arm64-v8a: `libnucleus_android.so` (`drivers/android/build-native.sh`) | 7.45 MiB (7,813,912 B); 3.8 MB gzip, 2.6 MB xz |
| Android x86_64 (emulators) | 9.3 MB |

## Targets

PLAN.md §M14.11 asks for targets set from the first results, and
§M14.20 is done when analytical queries beat PostgreSQL by them and
transactional workloads stay within their margin.  First set from the
first `bench/run.py` run (`79506d4`, 2026-10-27) — within 2× of
PostgreSQL on loads and updates, within 3× on scans, sorts and joins, at
least even on reads by key —, checked here by the results above (the
warm medians' ratios; geometric means over the queries) against the
native, tuned PostgreSQL 18.7:

| target | now | met |
|---|---|---|
| TPC-H SF 1, column tables: geometric mean ≤ 0.8× PostgreSQL's time | 0.26× | yes |
| ClickBench 1M rows, column table: geometric mean ≤ 0.5× | 0.14× | yes |
| column tables: no TPC-H or ClickBench query above 3× | the highest TPC-H Q19 0.86× (cold 1.12×), ClickBench Q39 0.47× | yes |
| row tables: geometric mean ≤ 2× (TPC-H, ClickBench) | TPC-H 0.50×, ClickBench 0.50× | yes |
| loads ≤ 2× (`bench/run.py`, TPC-H, ClickBench) | 0.51×; TPC-H 0.72× row, 0.66× column; ClickBench 0.87×, 0.84× | yes |
| updates and deletes ≤ 2× (`bench/run.py`) | update 0.52×, delete 0.95× (an LSM table: 0.65×, 1.49×) | yes |
| scans, aggregates, sorts and joins ≤ 3× (`bench/run.py`) | 0.33–0.78× (count(*) 0.41×, the filtered count cold 0.78×) | yes |
| reads by key ≤ 1× (`bench/run.py`) | 1.05×, the intervals overlapping (24.2 ms against 23.1 for 1,000 reads; cold 0.87×) | yes |

Against PostgreSQL in Docker with its defaults (the runs before
§M14.31) every target was met, reads by key at 0.5×; natively, with
its buffers sized for the machine, PostgreSQL's 1,000 reads by key took
24 ms, nucleus's 59: nucleus's own per-statement cost — planning every
literal anew and loopback TCP — which §M14.33 R2 took away (a read by
key's plan kept by its shape, the server on a Unix socket, the
session's floor lowered).  §M14.33 R3–R4 and the sweep before F1's
whole run (S1–S20) brought row tables from 1.27× (TPC-H) and 1.10×
(ClickBench) to 0.56× and 0.54× in the F1-end run, 0.50× and 0.50×
in this one; their worst queries now TPC-H Q8 1.04× (the intervals
overlapping) and ClickBench Q27 0.82×.  PostgreSQL's own suite load and
update vary between whole runs (load 1.03 s two runs ago, 1.74 s in the
F1-end run, 1.64 s here with rounds from 0.99 s; update 1.56 s then,
0.89 s here), so those two ratios move with it.  The CI's shared
runners are too noisy to fail on a ratio, so a target is checked here,
by a local run.

## Federation

PLAN.md §M24 X12, gh #54.  One process, `nucleus sql :memory: -c …`
(the release build; a wall-clock time a run, the best of three, 12 ms
of it the process's start), against DuckDB 2.0.1 (Python, in process)
on the same files, and PostgreSQL 18 with postgres_fdw on 127.0.0.1.
Files: 5 000 000 rows (`id`, `customer` — 20 000 of them, `total`,
`placed`, `qty`), Parquet (Snappy, row groups of 122 880 rows, 61 MB)
and CSV (186 MB), written by DuckDB.

| query | nucleus | nucleus, 1 thread | DuckDB, 1 thread | DuckDB, all |
|---|---:|---:|---:|---:|
| Parquet: `count(*), sum(total), min(placed)` | 0.026 s | 0.09 s | 0.036 s | 0.007 s |
| Parquet: `count(*) WHERE id BETWEEN …` (10 001 rows; row groups skipped) | 0.015 s | — | 0.001 s | 0.002 s |
| Parquet: `GROUP BY customer` of a filtered half, top 3 | 0.086 s | 0.26 s | 0.071 s | 0.019 s |
| Parquet: `count(*)` (the footer only) | 0.013 s | — | 0.000 s | 0.000 s |
| CSV: `count(*), sum(total)` | 0.145 s | 0.63 s | 0.348 s | 0.077 s |
| CSV: `GROUP BY customer` of a filtered half, top 3 | 0.23 s | 0.90 s | 0.51 s | 0.11 s |

A PostgreSQL table of 2 000 000 rows (`orders`: `id` its key, an index
on `customer`), from a second database of the same server:

| query | nucleus (`postgres`) | postgres_fdw |
|---|---:|---:|
| every row and column, to the client | 2.67 s | 1.93 s |
| a local table of 10 customers joined with it (`count`, `sum`) | 0.03 s (a bind join: their keys sent) | 0.81 s (every row fetched) |

Apple M2 Pro; 10 logical CPUs; 32 GiB; macOS 27.2.1 — nucleus 99752c3b
(PostgreSQL), gh #54 (files) — 2026-12-17

The `parquet` and `csv` connectors give their rows as column batches to
the vectorized executor, a Parquet row group or 4 MiB of a CSV file a
morsel of a parallel run (DOCS §8.53, "Read as columns").  What is left
of a group-by's time is the core's exact sums of doubles and the
hashing of its text keys; of a scan's, decoding (Snappy, the dictionary
indices) and, for CSV, parsing the fields.
