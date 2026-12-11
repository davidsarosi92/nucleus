#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Graph algorithms on LDBC Graphalytics-shaped graphs (PLAN.md §M17 GR4),
by §M14.31 P1's method.

    bench/graphs.py --nucleus target/release/nucleus [--scale 16] [--runs 5]
                    [--pg-data target/bench-pg | --psql "psql …" | --no-pg]
                    [--cache dir] [--timeout 600] [--out bench/results/graphs.json]

The graph is made here: Graph500's Kronecker (R-MAT) generator as its
specification describes it (2^scale vertices, 16 edges a vertex drawn
with the quadrant probabilities 0.57 / 0.19 / 0.19 / 0.05, the vertex
numbers permuted), then — as Graphalytics' graphs are — directed and
simple (no loops, no edge twice), each edge a weight uniform in (0, 1].
nucleus runs Graphalytics' algorithms as its graph functions: PageRank,
weakly connected components, BFS (hops from a source), SSSP (weights)
and — in place of label propagation — Leiden communities, with
triangles beside them.  Their answers are checked against the
definitions computed here in plain Python (NetworkX and igraph are not
used; their definitions are, PageRank's NetworkX's).  BFS is also run as
a recursive query — the one PostgreSQL has and that nucleus runs too —
and as SQL/PGQ `ANY SHORTEST` on nucleus: the same answer three ways.
"""

import argparse
import collections
import heapq
import os
import random
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import method  # noqa: E402
from common import NucleusSystem, PostgresSystem, loads, queries_by_method, report  # noqa: E402

SCHEMA = ["CREATE TABLE v (id BIGINT PRIMARY KEY)",
          "CREATE TABLE e (src BIGINT NOT NULL, dst BIGINT NOT NULL, w DOUBLE PRECISION NOT NULL, "
          "PRIMARY KEY (src, dst))"]
GRAPH = ("CREATE PROPERTY GRAPH g VERTEX TABLES (v) EDGE TABLES (e KEY (src, dst) "
         "SOURCE KEY (src) REFERENCES v (id) DESTINATION KEY (dst) REFERENCES v (id))")


def rmat(scale, seed=1):
    """Graph500's Kronecker generator, made simple and directed."""
    rng = random.Random(seed)
    n = 1 << scale
    perm = list(range(n))
    rng.shuffle(perm)
    a, b, c = 0.57, 0.19, 0.19
    edges = set()
    for _ in range(16 * n):
        u = v = 0
        for bit in range(scale):
            r = rng.random()
            if r < a:
                pass
            elif r < a + b:
                v |= 1 << bit
            elif r < a + b + c:
                u |= 1 << bit
            else:
                u |= 1 << bit
                v |= 1 << bit
        if u != v:
            edges.add((perm[u], perm[v]))
    edges = sorted(edges)
    # In (0, 1]: rounding could make the least 0.
    weights = [max(round(1.0 - rng.random(), 6), 1e-6) for _ in edges]
    return n, edges, weights


def data(cache, scale):
    """The vertex and edge files (made once, kept), and the graph."""
    vp, ep = (os.path.join(cache, f"rmat{scale}-{t}.tsv") for t in ("v", "e"))
    n, edges, weights = rmat(scale)
    if not (os.path.exists(vp) and os.path.exists(ep)):
        with open(vp + ".part", "w") as f:
            f.writelines(f"{i}\n" for i in range(n))
        with open(ep + ".part", "w") as f:
            f.writelines(f"{u}\t{v}\t{w!r}\n" for (u, v), w in zip(edges, weights))
        os.rename(vp + ".part", vp)
        os.rename(ep + ".part", ep)
    return vp, ep, n, edges, weights


def load(system, vp, ep):
    system.fresh(["e", "v"])
    system.script(SCHEMA)
    system.copy("v", vp)
    system.copy("e", ep)
    system.script([system.after_load] + ([GRAPH] if system.name == "nucleus" else []))


# The definitions, in plain Python.

def pagerank(n, edges, damping=0.85, iterations=100, tol=1e-6):
    out = [0] * n
    inn = [[] for _ in range(n)]
    for u, v in edges:
        out[u] += 1
        inn[v].append(u)
    x = [1.0 / n] * n
    for _ in range(iterations):
        dangling = sum(x[v] for v in range(n) if out[v] == 0)
        base = (1 - damping) / n + damping * dangling / n
        share = [x[v] / out[v] if out[v] else 0.0 for v in range(n)]
        nxt = [base + damping * sum(share[u] for u in inn[v]) for v in range(n)]
        moved = sum(abs(p - q) for p, q in zip(nxt, x))
        x = nxt
        if moved < n * tol:
            break
    return x


def components(n, edges):
    parent = list(range(n))

    def find(x):
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x
    for u, v in edges:
        a, b = find(u), find(v)
        if a != b:
            parent[max(a, b)] = min(a, b)
    return collections.Counter(find(v) for v in range(n))


def bfs(n, edges, s):
    adj = [[] for _ in range(n)]
    for u, v in edges:
        adj[u].append(v)
    d = {s: 0}
    q = collections.deque([s])
    while q:
        u = q.popleft()
        for v in adj[u]:
            if v not in d:
                d[v] = d[u] + 1
                q.append(v)
    return d


def dijkstra(n, edges, weights, s):
    adj = [[] for _ in range(n)]
    for (u, v), w in zip(edges, weights):
        adj[u].append((v, w))
    d = {s: 0.0}
    h = [(0.0, s)]
    while h:
        du, u = heapq.heappop(h)
        if du > d[u]:
            continue
        for v, w in adj[u]:
            if du + w < d.get(v, float("inf")):
                d[v] = du + w
                heapq.heappush(h, (d[v], v))
    return d


def triangles(n, edges):
    nb = [set() for _ in range(n)]
    for u, v in edges:
        nb[u].add(v)
        nb[v].add(u)
    rank = sorted(range(n), key=lambda v: (len(nb[v]), v))
    pos = [0] * n
    for i, v in enumerate(rank):
        pos[v] = i
    higher = [{u for u in nb[v] if pos[u] > pos[v]} for v in range(n)]
    return sum(len(higher[v] & higher[u]) for v in range(n) for u in higher[v])


def modularity(n, edges, community):
    """Modularity of the undirected reading (as Leiden optimizes it)."""
    m = len(edges)
    deg = collections.Counter()
    inside = 0
    for u, v in edges:
        deg[u] += 1
        deg[v] += 1
        inside += community[u] == community[v]
    tot = collections.Counter()
    for v in range(n):
        tot[community[v]] += deg[v]
    return inside / m - sum((t / (2 * m)) ** 2 for t in tot.values())


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--nucleus", required=True)
    ap.add_argument("--scale", type=int, default=16)
    ap.add_argument("--pg-data", default=os.path.join(method.ROOT, "target", "bench-pg"))
    ap.add_argument("--psql", default=None, help="a running PostgreSQL's psql command instead")
    ap.add_argument("--no-pg", action="store_true")
    ap.add_argument("--runs", type=int, default=method.RUNS)
    ap.add_argument("--retries", type=int, default=method.RETRIES)
    ap.add_argument("--timeout", type=float, default=600, help="seconds per query run")
    ap.add_argument("--cache", default=os.path.join(method.ROOT, "target", "graphs"))
    ap.add_argument("--out", "--json", dest="out", default=None)
    a = ap.parse_args()

    os.makedirs(a.cache, exist_ok=True)
    vp, ep, n, edges, weights = data(a.cache, a.scale)
    # The source: the vertex of most out-edges (Graphalytics picks one
    # of the large component).
    outdeg = collections.Counter(u for u, _ in edges)
    source = max(outdeg, key=lambda v: (outdeg[v], -v))
    print(f"graph: {n:,} vertices, {len(edges):,} edges; source {source}", file=sys.stderr, flush=True)

    # The answers by definition.
    ref = {}
    pr = pagerank(n, edges)
    ref["pagerank"] = sorted(range(n), key=lambda v: (-pr[v], v))[:10]
    comps = components(n, edges)
    ref["components"] = (len(comps), max(comps.values()))
    hops = bfs(n, edges, source)
    ref["bfs"] = (len(hops), sum(hops.values()), max(hops.values()))
    dist = dijkstra(n, edges, weights, source)
    ref["sssp"] = (len(dist), round(sum(dist.values()), 2))
    ref["triangles"] = 3 * triangles(n, edges)
    depth = max(hops.values())

    graph_queries = {
        "pagerank": "SELECT id FROM graph_pagerank(g) ORDER BY rank DESC, id LIMIT 10",
        "components": "SELECT count(*), max(c) FROM (SELECT component, count(*) AS c "
                      "FROM graph_components(g) GROUP BY component) AS x",
        "bfs": f"SELECT count(*), sum(distance), max(distance) FROM graph_shortest_paths(g, source => {source})",
        "sssp": f"SELECT count(*), round(sum(distance)::numeric, 3) "
                f"FROM graph_shortest_paths(g, source => {source}, weight => 'w')",
        "communities": "SELECT count(DISTINCT community) FROM graph_communities(g)",
        "triangles": "SELECT sum(triangles) FROM graph_triangles(g)",
        "bfs (ANY SHORTEST)": f"SELECT count(*), sum(n), max(n) FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST "
                              f"(a WHERE a.id = {source})-[]->*(b) COLUMNS (path_length(p) AS n))",
    }
    # Breadth first as a recursive query, to the depth found.
    recursive = {
        "bfs (recursive query)": f"WITH RECURSIVE r (v, d) AS (SELECT CAST({source} AS BIGINT), 0 UNION "
                                 f"SELECT e.dst, r.d + 1 FROM r JOIN e ON e.src = r.v WHERE r.d < {depth}) "
                                 "SELECT count(*), sum(d), max(d) FROM (SELECT v, min(d) AS d FROM r GROUP BY v) AS x",
    }
    nucleus = NucleusSystem(a.nucleus, "nucleus")
    systems = [nucleus]
    try:
        if not a.no_pg:
            systems.append(PostgresSystem(a.pg_data, a.psql))
        env = method.environment({s.name: s.describe() for s in systems}, data=[vp, ep], where=nucleus.work)
        env["graph"] = {"scale": a.scale, "vertices": n, "edges": len(edges), "source": source,
                        "generator": "Graph500 Kronecker (R-MAT 0.57/0.19/0.19/0.05), simple, directed"}
        load_samples = loads(systems, lambda s: load(s, vp, ep), a.runs)
        plans = {}
        samples, answers = queries_by_method([nucleus], graph_queries, a.runs, a.timeout, a.retries, plans)
        rs, ranswers = queries_by_method(systems, recursive, a.runs, a.timeout, a.retries, plans)
        samples += rs
        rows = nucleus.results(
            "SELECT id, community FROM graph_communities(g)")
        community = {int(float(r[0])): int(float(r[1])) for r in rows}
        q = modularity(n, edges, community)
    finally:
        for s in systems:
            s.close()

    def num(x):
        # (the results come normalized to cents)
        f = round(float(x), 2)
        return int(f) if f == int(f) else f
    got = {k: v for k, v in answers["nucleus"].items() if v is not None}
    checks = {}
    for name, rows in got.items():
        flat = [num(c) for r in rows for c in r]
        if name == "pagerank":
            want = ref["pagerank"]
        elif name == "communities":
            checks[name] = f"no definition to check against: modularity {q:.4f}"
            continue
        elif name.startswith("bfs"):
            want = list(ref["bfs"])
        else:
            want = list(ref[name]) if isinstance(ref[name], tuple) else [ref[name]]
        checks[name] = "same" if flat == want else f"DIFFERENT: {flat} vs {want}"
    for sname, ans in ranswers.items():
        r = ans.get("bfs (recursive query)")
        if r is not None:
            flat = [num(c) for row in r for c in row]
            verdict = "same" if flat == list(ref["bfs"]) else f"DIFFERENT: {flat}"
            checks[f"bfs (recursive query) on {sname}"] = verdict
    env["communities"] = {"count": len(set(community.values())), "modularity": round(q, 4)}
    baseline = None if a.no_pg else "postgresql"
    report(f"Graph algorithms, R-MAT scale {a.scale} ({n:,} vertices, {len(edges):,} edges)", samples,
           load_samples, checks, env, baseline, "load (COPY, ANALYZE, the graph)")
    print(f"Leiden: {env['communities']['count']} communities, modularity {q:.4f}")
    if a.out:
        method.write(a.out, "graphs", env, samples + load_samples,
                     {"baseline": baseline, "checks": checks, "plans": plans})
    if any("DIFFERENT" in c for c in checks.values()):
        sys.exit("some results differ")


if __name__ == "__main__":
    main()
