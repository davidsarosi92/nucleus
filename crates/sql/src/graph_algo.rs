// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Graph algorithms over a property graph (PLAN.md §M17 GR1–GR2): a
//! compressed sparse row (CSR) made from the graph's edge tables when the
//! call runs — DuckPGQ's way, no storage of its own — and the algorithms
//! run on it.
//!
//! ```sql
//! SELECT * FROM graph_pagerank(g);
//! SELECT * FROM graph_components(g, vertices => 'Person', edges => 'knows');
//! ```
//!
//! A call is a `FROM` item of its own ([`crate::ast::GraphCall`]): the
//! binder reads each vertex table's key (and the columns its edges
//! reference) and each edge table's ends as ordinary queries — so the
//! reader's privileges and row security apply, and a vertex a reader
//! cannot see is not in the graph — under a [`Plan::Graph`] node, which
//! numbers the vertices in the order they are read, joins each edge's
//! ends to them by their encoded keys (an end matching no vertex leaves
//! the edge out), builds the CSR, both directions, and runs the
//! algorithm.  Each row of the result is a vertex: its table's name in the
//! graph, its key, and the algorithm's values.
//!
//! [`Plan::Graph`]: crate::plan::Plan::Graph

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::exec::{Rows, env};
use crate::expr::{Ctx, Env, Expr};
use crate::fasthash::FastMap;
use crate::types::{Row, Value};

/// A graph algorithm a [`GraphRun`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    /// `graph_pagerank`.
    PageRank,
    /// `graph_components`: weakly connected.
    Components,
    /// `graph_degrees`.
    Degrees,
    /// `graph_shortest_paths`: from one vertex (§M17 GR2).
    ShortestPaths,
    /// `graph_communities`: Leiden.
    Communities,
    /// `graph_triangles`.
    Triangles,
    /// `graph_betweenness`: Brandes.
    Betweenness,
    /// `graph_similarity`: Jaccard of the neighbours.
    Similarity,
}

/// An option of a graph algorithm.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Opt {
    /// A number, with its default.
    Number(f64),
    /// A value of the vertices' key (`source`, `target`).
    Key,
    /// An edge property's name, a string (`weight`).
    Property,
}

/// A column of a graph algorithm's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    /// Text: a vertex table's name in the graph.
    Element,
    /// A vertex's key (typed when the vertex tables' keys agree).
    Key,
    /// A double.
    Float,
    /// A `bigint`.
    BigInt,
}

impl Algorithm {
    const ALL: [Algorithm; 8] = [
        Self::PageRank,
        Self::Components,
        Self::Degrees,
        Self::ShortestPaths,
        Self::Communities,
        Self::Triangles,
        Self::Betweenness,
        Self::Similarity,
    ];

    /// By its function's name.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    /// Its function's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::PageRank => "graph_pagerank",
            Self::Components => "graph_components",
            Self::Degrees => "graph_degrees",
            Self::ShortestPaths => "graph_shortest_paths",
            Self::Communities => "graph_communities",
            Self::Triangles => "graph_triangles",
            Self::Betweenness => "graph_betweenness",
            Self::Similarity => "graph_similarity",
        }
    }

    /// Its options (besides `vertices` and `edges`).
    pub fn options(self) -> &'static [(&'static str, Opt)] {
        match self {
            Self::PageRank => &[
                ("damping", Opt::Number(0.85)),
                ("iterations", Opt::Number(100.0)),
                ("tolerance", Opt::Number(1e-6)),
            ],
            Self::ShortestPaths => &[
                ("source", Opt::Key),
                ("target", Opt::Key),
                ("weight", Opt::Property),
            ],
            Self::Communities => &[("resolution", Opt::Number(1.0)), ("seed", Opt::Number(1.0))],
            Self::Betweenness => &[("samples", Opt::Number(0.0)), ("seed", Opt::Number(1.0))],
            Self::Similarity => &[("top", Opt::Number(10.0))],
            Self::Components | Self::Degrees | Self::Triangles => &[],
        }
    }

    /// The options it cannot run without.
    pub fn required(self) -> &'static [&'static str] {
        match self {
            Self::ShortestPaths => &["source"],
            _ => &[],
        }
    }

    /// Its columns.
    pub fn columns(self) -> Vec<(&'static str, Col)> {
        let mut out = vec![("element", Col::Element), ("id", Col::Key)];
        out.extend(match self {
            Self::PageRank => vec![("rank", Col::Float)],
            Self::Components => vec![("component", Col::BigInt)],
            Self::Degrees => vec![("in_degree", Col::BigInt), ("out_degree", Col::BigInt)],
            Self::ShortestPaths => vec![
                ("distance", Col::Float),
                ("previous_element", Col::Element),
                ("previous", Col::Key),
            ],
            Self::Communities => vec![("community", Col::BigInt)],
            Self::Triangles => vec![("triangles", Col::BigInt)],
            Self::Betweenness => vec![("betweenness", Col::Float)],
            Self::Similarity => vec![
                ("other_element", Col::Element),
                ("other", Col::Key),
                ("similarity", Col::Float),
            ],
        });
        out
    }
}

/// A vertex table's rows as a [`GraphRun`] reads them: its key's columns
/// first, then each list of columns some edge's end references.
#[derive(Clone, Debug, PartialEq)]
pub struct VertexInput {
    /// Its name in the graph.
    pub element: String,
    /// Its key's columns (the first of the row).
    pub key: usize,
    /// Per list of columns edges reference, their places in the row.
    pub refs: Vec<Vec<usize>>,
}

/// An edge table's rows as a [`GraphRun`] reads them: its source's
/// columns, then its destination's.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeInput {
    /// The source's vertex input and its list of referenced columns.
    pub source: (usize, usize),
    /// The destination's.
    pub destination: (usize, usize),
    /// The source's columns (the first of the row; the destination's
    /// follow).
    pub width: usize,
    /// The row ends with the edge's weight.
    pub weight: bool,
}

/// A [`Plan::Graph`](crate::plan::Plan::Graph)'s call: its inputs are the
/// vertex tables' then the edge tables'.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphRun {
    /// The algorithm.
    pub algorithm: Algorithm,
    /// The graph's name (for `EXPLAIN`).
    pub graph: String,
    /// Its options, each a value fixed for the call.
    pub options: Vec<(String, Expr)>,
    /// The vertex inputs.
    pub vertices: Vec<VertexInput>,
    /// The edge inputs.
    pub edges: Vec<EdgeInput>,
    /// The key given as text (its tables' keys differ in kind or number).
    pub key_text: bool,
}

impl GraphRun {
    /// Its row's width.
    pub fn width(&self) -> usize {
        self.algorithm.columns().len()
    }

    /// `EXPLAIN`'s line.
    pub fn show(&self) -> String {
        format!(
            "Graph: {} over {} ({} vertex tables, {} edge tables)",
            self.algorithm.name(),
            self.graph,
            self.vertices.len(),
            self.edges.len()
        )
    }
}

/// A directed graph's adjacency, both ways: vertex `v`'s out-neighbours
/// are `out[out_at[v]..out_at[v + 1]]`, its in-neighbours likewise; the
/// edge each out-neighbour is by (its index in the edges given).
pub struct Csr {
    /// Vertices.
    pub n: usize,
    out_at: Vec<usize>,
    out: Vec<u32>,
    out_edge: Vec<u32>,
    in_at: Vec<usize>,
    inn: Vec<u32>,
}

impl Csr {
    /// From `edges` (parallel edges kept, each counting).
    pub fn new(n: usize, edges: &[(u32, u32)]) -> Self {
        let offsets = |key: &dyn Fn(&(u32, u32)) -> u32| {
            let mut at = vec![0usize; n + 1];
            for e in edges {
                at[key(e) as usize + 1] += 1;
            }
            for v in 0..n {
                at[v + 1] += at[v];
            }
            at
        };
        let out_at = offsets(&|e| e.0);
        let mut next = out_at.clone();
        let mut out = vec![0u32; edges.len()];
        let mut out_edge = vec![0u32; edges.len()];
        for (i, &(a, b)) in edges.iter().enumerate() {
            let at = &mut next[a as usize];
            out[*at] = b;
            out_edge[*at] = i as u32;
            *at += 1;
        }
        let in_at = offsets(&|e| e.1);
        let mut next = in_at.clone();
        let mut inn = vec![0u32; edges.len()];
        for &(a, b) in edges {
            inn[next[b as usize]] = a;
            next[b as usize] += 1;
        }
        Csr {
            n,
            out_at,
            out,
            out_edge,
            in_at,
            inn,
        }
    }

    /// `v`'s out-neighbours.
    pub fn out(&self, v: usize) -> &[u32] {
        &self.out[self.out_at[v]..self.out_at[v + 1]]
    }

    /// `v`'s in-neighbours.
    pub fn inn(&self, v: usize) -> &[u32] {
        &self.inn[self.in_at[v]..self.in_at[v + 1]]
    }

    /// Edges.
    pub fn edges(&self) -> usize {
        self.out.len()
    }
}

/// `f(range)` over `0..n` cut into a part per thread (one where the work
/// is small or there are no threads), the parts' results in order.
fn parts<T: Send>(n: usize, f: impl Fn(std::ops::Range<usize>) -> T + Sync) -> Vec<T> {
    let threads = crate::budget::workers().min(n / 4096).max(1);
    if threads == 1 {
        return vec![f(0..n)];
    }
    let size = n.div_ceil(threads);
    std::thread::scope(|sc| {
        let f = &f;
        let hs: Vec<_> = (0..threads)
            .map(|t| {
                let r = t * size..((t + 1) * size).min(n);
                sc.spawn(move || crate::budget::as_worker(|| f(r)))
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("a graph worker panicked"))
            .collect()
    })
}

/// PageRank by power iteration, as NetworkX's `pagerank` defines it: a
/// vertex without out-edges gives its rank to all alike; stopped when the
/// ranks moved by less than `n · tolerance` in all, or after `iterations`.
pub fn pagerank(g: &Csr, damping: f64, iterations: usize, tolerance: f64) -> Result<Vec<f64>> {
    let n = g.n;
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut x = vec![1.0 / n as f64; n];
    let degree: Vec<f64> = (0..n).map(|v| g.out(v).len() as f64).collect();
    for _ in 0..iterations {
        crate::budget::charge_work(g.edges() as u64 + n as u64)?;
        // Each vertex's share along each out-edge; the dangling ones' rank.
        let share: Vec<f64> = (0..n)
            .map(|v| {
                if degree[v] > 0.0 {
                    x[v] / degree[v]
                } else {
                    0.0
                }
            })
            .collect();
        let dangling: f64 = (0..n).filter(|&v| degree[v] == 0.0).map(|v| x[v]).sum();
        let base = (1.0 - damping) / n as f64 + damping * dangling / n as f64;
        let next: Vec<f64> = parts(n, |r| {
            r.map(|v| base + damping * g.inn(v).iter().map(|&u| share[u as usize]).sum::<f64>())
                .collect::<Vec<f64>>()
        })
        .concat();
        let moved: f64 = next.iter().zip(&x).map(|(a, b)| (a - b).abs()).sum();
        x = next;
        if moved < n as f64 * tolerance {
            break;
        }
    }
    Ok(x)
}

/// Weakly connected components by Afforest (Sutton, Ben-Nun, Barak,
/// IPDPS 2018): two neighbours of each vertex linked first, the
/// component most vertices then joined found from a sample, and only the
/// vertices outside it link the rest of their edges.  Each vertex's
/// component numbered in the order of its least vertex.
pub fn components(g: &Csr) -> Result<Vec<u64>> {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    let n = g.n;
    let comp: Vec<AtomicU32> = (0..n as u32).map(AtomicU32::new).collect();
    // Hooks the larger root under the smaller (a compare-and-swap: the
    // parts link at once).
    let link = |u: u32, v: u32| {
        let mut p1 = comp[u as usize].load(Relaxed);
        let mut p2 = comp[v as usize].load(Relaxed);
        while p1 != p2 {
            let (high, low) = if p1 > p2 { (p1, p2) } else { (p2, p1) };
            let ph = comp[high as usize].load(Relaxed);
            if ph == low {
                break;
            }
            if ph == high
                && comp[high as usize]
                    .compare_exchange(high, low, Relaxed, Relaxed)
                    .is_ok()
            {
                break;
            }
            p1 = comp[comp[high as usize].load(Relaxed) as usize].load(Relaxed);
            p2 = comp[low as usize].load(Relaxed);
        }
    };
    let compress = || {
        parts(n, |r| {
            for v in r {
                loop {
                    let p = comp[v].load(Relaxed);
                    let pp = comp[p as usize].load(Relaxed);
                    if p == pp {
                        break;
                    }
                    comp[v].store(pp, Relaxed);
                }
            }
        });
    };
    // Either way round: a vertex's neighbours are its out- then in-edges.
    let neighbour = |v: usize, i: usize| -> Option<u32> {
        let (o, inn) = (g.out(v), g.inn(v));
        o.get(i).or_else(|| inn.get(i - o.len().min(i))).copied()
    };
    const ROUNDS: usize = 2;
    for i in 0..ROUNDS {
        crate::budget::charge_work(n as u64)?;
        parts(n, |r| {
            for v in r {
                if let Some(u) = neighbour(v, i) {
                    link(v as u32, u);
                }
            }
        });
        compress();
    }
    // The component most of a sample is in.
    let largest = if n == 0 {
        0
    } else {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..1024.min(n) {
            x = crate::kernels::mix(x);
            *counts
                .entry(comp[(x % n as u64) as usize].load(Relaxed))
                .or_default() += 1;
        }
        counts
            .into_iter()
            .max_by_key(|&(c, k)| (k, std::cmp::Reverse(c)))
            .map_or(0, |(c, _)| c)
    };
    crate::budget::charge_work(g.edges() as u64)?;
    parts(n, |r| {
        for v in r {
            if comp[v].load(Relaxed) == largest {
                continue;
            }
            let deg = g.out(v).len() + g.inn(v).len();
            for i in ROUNDS..deg {
                if let Some(u) = neighbour(v, i) {
                    link(v as u32, u);
                }
            }
        }
    });
    compress();
    // Numbered by their least vertex (each root is its component's
    // least: a root only ever hooks under a smaller one).
    let mut number = vec![u64::MAX; n];
    let mut next = 0u64;
    let mut out = Vec::with_capacity(n);
    for c in &comp {
        let root = c.load(Relaxed) as usize;
        if number[root] == u64::MAX {
            number[root] = next;
            next += 1;
        }
        out.push(number[root]);
    }
    Ok(out)
}

/// No vertex (a path's start has no previous).
const NONE: u32 = u32::MAX;

/// Each vertex's neighbours either way round, without itself, each once,
/// in order: the graph as an undirected simple one.
fn neighbours(g: &Csr) -> Vec<Vec<u32>> {
    parts(g.n, |r| {
        r.map(|v| {
            let mut ns: Vec<u32> = g
                .out(v)
                .iter()
                .chain(g.inn(v))
                .copied()
                .filter(|&u| u as usize != v)
                .collect();
            ns.sort_unstable();
            ns.dedup();
            ns
        })
        .collect::<Vec<_>>()
    })
    .concat()
}

/// Each vertex's out-neighbours, each once (a simple directed graph).
fn simple_out(g: &Csr) -> Vec<Vec<u32>> {
    parts(g.n, |r| {
        r.map(|v| {
            let mut ns = g.out(v).to_vec();
            ns.sort_unstable();
            ns.dedup();
            ns
        })
        .collect::<Vec<_>>()
    })
    .concat()
}

/// Hops from `s` along out-edges, and each vertex's previous on a
/// shortest path — breadth first, direction-optimizing (Beamer, Asanović
/// & Patterson, SC 2012): a large frontier looks the other way, each
/// unreached vertex asking its in-neighbours whether one is in it.  Stops
/// once `target` is reached.
pub fn bfs(g: &Csr, s: u32, target: Option<u32>) -> Result<(Vec<f64>, Vec<u32>)> {
    let n = g.n;
    let mut dist = vec![f64::INFINITY; n];
    let mut prev = vec![NONE; n];
    dist[s as usize] = 0.0;
    let mut frontier = vec![s];
    let mut level = 0.0;
    // Edges not yet looked at from the unreached side, roughly.
    let mut unexplored = g.edges();
    const ALPHA: usize = 14;
    const BETA: usize = 24;
    while !frontier.is_empty() {
        crate::budget::charge_work(frontier.len() as u64)?;
        if target.is_some_and(|t| dist[t as usize].is_finite()) {
            break;
        }
        level += 1.0;
        let scout: usize = frontier.iter().map(|&v| g.out(v as usize).len()).sum();
        let mut next = Vec::new();
        if scout > unexplored / ALPHA && frontier.len() > n / BETA {
            // Bottom up: each unreached vertex finds a parent in the frontier.
            let mut in_frontier = vec![false; n];
            for &v in &frontier {
                in_frontier[v as usize] = true;
            }
            for v in 0..n {
                if dist[v].is_finite() {
                    continue;
                }
                if let Some(&p) = g.inn(v).iter().find(|&&p| in_frontier[p as usize]) {
                    dist[v] = level;
                    prev[v] = p;
                    next.push(v as u32);
                }
            }
        } else {
            for &v in &frontier {
                for &u in g.out(v as usize) {
                    if !dist[u as usize].is_finite() {
                        dist[u as usize] = level;
                        prev[u as usize] = v;
                        next.push(u);
                    }
                }
            }
        }
        unexplored = unexplored.saturating_sub(scout);
        frontier = next;
    }
    Ok((dist, prev))
}

/// The out-edges' weights beside the out-neighbours (`w[i]` the weight of
/// the edge to `g.out[i]`), and the least, greatest and total weight.
struct Weighted {
    w: Vec<f64>,
    least: f64,
    most: f64,
    sum: f64,
}

impl Weighted {
    /// Put in the out-neighbours' order, on several threads where many.
    fn new(g: &Csr, weights: &[f64]) -> Self {
        let m = g.out.len();
        // Zeroed pages, written by the threads.
        let mut w = vec![0f64; m];
        let fill = |at: usize, part: &mut [f64]| {
            let (mut least, mut most, mut sum) = (f64::INFINITY, f64::NEG_INFINITY, 0.0);
            for (j, slot) in part.iter_mut().enumerate() {
                let x = weights[g.out_edge[at + j] as usize];
                *slot = x;
                least = least.min(x);
                most = most.max(x);
                sum += x;
            }
            (least, most, sum)
        };
        let threads = crate::budget::workers().min(m / 65536).max(1);
        let size = m.div_ceil(threads).max(1);
        let parts: Vec<(f64, f64, f64)> = if threads == 1 {
            vec![fill(0, &mut w)]
        } else {
            std::thread::scope(|sc| {
                let hs: Vec<_> = w
                    .chunks_mut(size)
                    .enumerate()
                    .map(|(t, part)| {
                        let fill = &fill;
                        sc.spawn(move || fill(t * size, part))
                    })
                    .collect();
                hs.into_iter()
                    .map(|h| h.join().expect("a graph worker panicked"))
                    .collect()
            })
        };
        let (least, most, sum) = parts.into_iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY, 0.0),
            |(a, b, c), (x, y, z)| (a.min(x), b.max(y), c + z),
        );
        Weighted {
            w,
            least,
            most,
            sum,
        }
    }

    /// `v`'s out-edges: (neighbour, weight).
    fn of<'a>(&'a self, g: &'a Csr, v: usize) -> impl Iterator<Item = (u32, f64)> + 'a {
        let r = g.out_at[v]..g.out_at[v + 1];
        g.out[r.clone()]
            .iter()
            .copied()
            .zip(self.w[r].iter().copied())
    }
}

/// Least total weight from `s` along out-edges (weights 0 or more), and
/// each vertex's previous: delta-stepping on several threads where the
/// graph is large and every weight positive, else Dijkstra's.  The same
/// distances either way (each the least over the paths of their weights
/// added in order), and the same previous vertices.
pub fn shortest_paths(
    g: &Csr,
    weights: &[f64],
    s: u32,
    target: Option<u32>,
) -> Result<(Vec<f64>, Vec<u32>)> {
    let threads = crate::budget::workers();
    let wt = Weighted::new(g, weights);
    // With weights of 0 Dijkstra's settles equally near vertices in an
    // order of its own, which decides their previous vertices.
    let positive = wt.least > 0.0 && wt.most.is_finite();
    if threads > 1
        && positive
        && wt.w.len() >= DELTA_FROM
        && let Some(out) = delta_stepping(g, &wt, s, target, threads)?
    {
        return Ok(out);
    }
    dijkstra(g, &wt, s, target)
}

/// The fewest edges for which delta-stepping's threads pay.
const DELTA_FROM: usize = 1 << 16;

/// Least total weight from `s` along out-edges (weights 0 or more), and
/// each vertex's previous — Dijkstra's, by a binary heap.  Stops once
/// `target` is settled.
fn dijkstra(g: &Csr, wt: &Weighted, s: u32, target: Option<u32>) -> Result<(Vec<f64>, Vec<u32>)> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let n = g.n;
    let mut dist = vec![f64::INFINITY; n];
    let mut prev = vec![NONE; n];
    let mut done = vec![false; n];
    dist[s as usize] = 0.0;
    // Distances are never negative: their bits order as they do.
    let mut heap = BinaryHeap::new();
    heap.push(Reverse((0f64.to_bits(), s)));
    while let Some(Reverse((d, v))) = heap.pop() {
        let v = v as usize;
        if done[v] {
            continue;
        }
        done[v] = true;
        if target.is_some_and(|t| t as usize == v) {
            break;
        }
        let d = f64::from_bits(d);
        crate::budget::charge_work(g.out(v).len() as u64 + 1)?;
        for (u, w) in wt.of(g, v) {
            let nd = d + w;
            if nd < dist[u as usize] {
                dist[u as usize] = nd;
                prev[u as usize] = v as u32;
                heap.push(Reverse((nd.to_bits(), u)));
            }
        }
    }
    Ok((dist, prev))
}

/// A barrier its threads spin at, then yield at: a round of
/// delta-stepping is too short for a sleeping thread's wake-up (a nap of
/// 20 µs cost a round 140 µs).
struct Spin {
    n: usize,
    count: std::sync::atomic::AtomicUsize,
    round: std::sync::atomic::AtomicUsize,
}

impl Spin {
    fn new(n: usize) -> Self {
        Spin {
            n,
            count: std::sync::atomic::AtomicUsize::new(0),
            round: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn wait(&self) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
        let r = self.round.load(Acquire);
        if self.count.fetch_add(1, AcqRel) + 1 == self.n {
            self.count.store(0, Release);
            self.round.fetch_add(1, Release);
            return;
        }
        let mut i = 0u32;
        while self.round.load(Acquire) == r {
            if i < 256 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
            i = i.saturating_add(1);
        }
    }
}

/// A thread's buckets of vertices to look at, by tentative distance
/// (bucket `b` holds `[b·Δ, (b+1)·Δ)`): the next `NEAR` buckets in a
/// ring, the farther ones in a list put in the ring as it comes near.
struct Buckets {
    ring: Vec<Vec<u32>>,
    far: Vec<(usize, u32)>,
}

const NEAR: usize = 64;

impl Buckets {
    fn new() -> Self {
        Buckets {
            ring: (0..NEAR).map(|_| Vec::new()).collect(),
            far: Vec::new(),
        }
    }

    /// `v` into bucket `b`, the current one being `at`.
    fn push(&mut self, b: usize, at: usize, v: u32) {
        if b < at + NEAR {
            self.ring[b % NEAR].push(v);
        } else {
            self.far.push((b, v));
        }
    }

    /// The far ones now near (the current bucket `at`) into the ring.
    fn draw_near(&mut self, at: usize) {
        let mut i = 0;
        while i < self.far.len() {
            let (b, v) = self.far[i];
            if b < at + NEAR {
                self.ring[b % NEAR].push(v);
                self.far.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }
}

/// Δ as a multiple of the mean weight over the mean out-degree (measured
/// on R-MAT graphs: 0.5–1 alike, 2 and more slower).
const DELTA_SCALE: f64 = 1.0;

/// Rounds of at least this many edges are shared among the threads.
const SHARED: usize = 4096;

/// Delta-stepping (Meyer & Sanders, *Δ-stepping: a parallelizable
/// shortest path algorithm*, J. Algorithms 2003), its edges not split in
/// light and heavy (as the GAP benchmark suite's description of it): the
/// vertices of the least bucket not empty relaxed in rounds, a round's
/// vertices shared among the threads, a vertex whose distance fell put in
/// its new bucket — the current one again, or a later; the next round the
/// least bucket not empty.  A round of few edges the calling thread does
/// alone (no waking the others).  The calling thread also gathers each
/// round and counts its work against the statement's budget.  Then each
/// vertex's previous: of the in-neighbours its distance comes from, the
/// nearest, the least numbered among equals — the one Dijkstra's would
/// have settled first.  `None` where a vertex's distance comes only from
/// one as far (a weight too small to add anything): Dijkstra's decides.
fn delta_stepping(
    g: &Csr,
    wt: &Weighted,
    s: u32,
    target: Option<u32>,
    threads: usize,
) -> Result<Option<(Vec<f64>, Vec<u32>)>> {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};
    use std::sync::{Mutex, RwLock};
    let n = g.n;
    // Δ: the mean weight over the mean out-degree — a vertex's edges then
    // reach about one bucket ahead (Meyer & Sanders's Θ(1/d)).
    let m = wt.w.len().max(1) as f64;
    let delta = wt.sum / m * DELTA_SCALE / (m / n as f64).max(1.0);
    // Weights so far apart that the buckets could not be numbered.
    let span = wt.most * n as f64 / delta;
    if span.is_nan() || span >= 1e15 {
        return Ok(None);
    }
    let bucket = |d: f64| (d / delta) as usize;
    let dist: Vec<AtomicU64> = (0..n)
        .map(|_| AtomicU64::new(f64::INFINITY.to_bits()))
        .collect();
    dist[s as usize].store(0f64.to_bits(), Relaxed);
    let buckets: Vec<Mutex<Buckets>> = (0..threads).map(|_| Mutex::new(Buckets::new())).collect();
    let frontier = RwLock::new(vec![s]);
    let current = AtomicUsize::new(0);
    let cursor = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let spin = Spin::new(threads);
    let relax = |v: u32, b: usize, mine: &mut Buckets| {
        let d = f64::from_bits(dist[v as usize].load(Relaxed));
        // Looked at already, from a nearer bucket.
        if bucket(d) != b {
            return;
        }
        for (u, w) in wt.of(g, v as usize) {
            let nd = d + w;
            let bits = nd.to_bits();
            // Read first: a hub's distance, written by every thread at
            // once, would bounce between their caches.
            let at_u = &dist[u as usize];
            if bits < at_u.load(Relaxed) && bits < at_u.fetch_min(bits, Relaxed) {
                mine.push(bucket(nd), b, u);
            }
        }
    };
    // A thread's share of a round: chunks of its vertices taken in turn.
    let share = |t: usize| {
        const CHUNK: usize = 64;
        let f = frontier.read().expect("frontier");
        let b = current.load(Acquire);
        let mut mine = buckets[t].lock().expect("buckets");
        loop {
            let i = cursor.fetch_add(CHUNK, Relaxed);
            if i >= f.len() {
                break;
            }
            for &v in &f[i..(i + CHUNK).min(f.len())] {
                relax(v, b, &mut mine);
            }
        }
    };
    std::thread::scope(|sc| -> Result<()> {
        for t in 1..threads {
            let (spin, stop, share) = (&spin, &stop, &share);
            sc.spawn(move || {
                crate::budget::as_worker(|| {
                    loop {
                        spin.wait();
                        if stop.load(Acquire) {
                            break;
                        }
                        share(t);
                        spin.wait();
                    }
                })
            });
        }
        let release = || {
            stop.store(true, Release);
            spin.wait();
        };
        let mut seen = vec![u32::MAX; n];
        let mut round = 0u32;
        let mut b = 0usize;
        loop {
            let f = frontier.read().expect("frontier");
            let work: usize = f.iter().map(|&v| g.out(v as usize).len()).sum();
            drop(f);
            if let Err(e) = crate::budget::charge_work(work as u64 + 1) {
                release();
                return Err(e);
            }
            current.store(b, Release);
            if work >= SHARED && threads > 1 {
                cursor.store(0, Release);
                spin.wait();
                share(0);
                spin.wait();
            } else {
                let f = frontier.read().expect("frontier");
                let mut mine = buckets[0].lock().expect("buckets");
                for &v in f.iter() {
                    relax(v, b, &mut mine);
                }
            }
            // The next round: the least bucket not empty, all threads'.
            let mut all: Vec<_> = buckets.iter().map(|m| m.lock().expect("buckets")).collect();
            let next = (b..b + NEAR)
                .find(|&c| all.iter().any(|m| !m.ring[c % NEAR].is_empty()))
                .or_else(|| all.iter().flat_map(|m| m.far.iter().map(|&(c, _)| c)).min());
            let Some(next) = next else { break };
            // The target's distance is settled once its bucket is done.
            if target.is_some_and(|t| {
                let d = f64::from_bits(dist[t as usize].load(Relaxed));
                d.is_finite() && bucket(d) < next
            }) {
                break;
            }
            b = next;
            round = round.wrapping_add(1);
            let mut f = frontier.write().expect("frontier");
            f.clear();
            for m in all.iter_mut() {
                m.draw_near(b);
                for v in m.ring[b % NEAR].drain(..) {
                    if seen[v as usize] != round {
                        seen[v as usize] = round;
                        f.push(v);
                    }
                }
            }
        }
        release();
        Ok(())
    })?;
    let dist: Vec<f64> = dist
        .into_iter()
        .map(|d| f64::from_bits(d.into_inner()))
        .collect();
    // Each vertex's previous: of its in-neighbours its distance comes
    // from, the nearest, then the least numbered as near.
    let wanted =
        |v: usize| v != s as usize && dist[v].is_finite() && target.is_none_or(|t| t as usize == v);
    let tight = |u: usize, v: usize, w: f64| dist[u] < dist[v] && dist[u] + w == dist[v];
    if let Some(t) = target {
        // The target's in-neighbours alone.
        let t = t as usize;
        let mut prev = vec![NONE; n];
        if wanted(t) {
            let best = g
                .inn(t)
                .iter()
                .filter(|&&u| {
                    wt.of(g, u as usize)
                        .any(|(v, w)| v as usize == t && tight(u as usize, t, w))
                })
                .map(|&u| (dist[u as usize].to_bits(), u))
                .min();
            match best {
                Some((_, u)) => prev[t] = u,
                None => return Ok(None),
            }
        }
        return Ok(Some((dist, prev)));
    }
    // Over the out-edges: the nearest such in-neighbour's distance, then
    // the least numbered at it.
    let nearest: Vec<AtomicU64> = (0..n).map(|_| AtomicU64::new(u64::MAX)).collect();
    let least: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(NONE)).collect();
    parts(n, |r| {
        for u in r.filter(|&u| dist[u].is_finite()) {
            for (v, w) in wt.of(g, u) {
                if wanted(v as usize) && tight(u, v as usize, w) {
                    nearest[v as usize].fetch_min(dist[u].to_bits(), Relaxed);
                }
            }
        }
    });
    parts(n, |r| {
        for u in r.filter(|&u| dist[u].is_finite()) {
            for (v, w) in wt.of(g, u) {
                let v = v as usize;
                if wanted(v) && dist[u].to_bits() == nearest[v].load(Relaxed) && tight(u, v, w) {
                    least[v].fetch_min(u as u32, Relaxed);
                }
            }
        }
    });
    let mut prev = vec![NONE; n];
    for (v, p) in prev.iter_mut().enumerate() {
        if wanted(v) {
            match least[v].load(Relaxed) {
                NONE => return Ok(None),
                u => *p = u,
            }
        }
    }
    Ok(Some((dist, prev)))
}

/// Each vertex's triangles, the graph read as undirected and simple
/// (NetworkX's `triangles`): each triangle found once, from its vertex of
/// least degree, by merging sorted neighbour lists — then counted at all
/// three.
pub fn triangles(g: &Csr) -> Result<Vec<u64>> {
    let ns = neighbours(g);
    let n = g.n;
    let rank = |v: u32| (ns[v as usize].len(), v);
    // Each vertex's neighbours ranked after it, in id order.
    let up: Vec<Vec<u32>> = (0..n)
        .map(|v| {
            ns[v]
                .iter()
                .copied()
                .filter(|&u| rank(u) > rank(v as u32))
                .collect()
        })
        .collect();
    crate::budget::charge_work(up.iter().map(|u| u.len() as u64).sum())?;
    let counts = parts(n, |r| {
        let mut c = vec![0u64; n];
        for v in r {
            for &u in &up[v] {
                let (a, b) = (&up[v], &up[u as usize]);
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    match a[i].cmp(&b[j]) {
                        std::cmp::Ordering::Less => i += 1,
                        std::cmp::Ordering::Greater => j += 1,
                        std::cmp::Ordering::Equal => {
                            c[v] += 1;
                            c[u as usize] += 1;
                            c[a[i] as usize] += 1;
                            i += 1;
                            j += 1;
                        }
                    }
                }
            }
        }
        c
    });
    let mut out = vec![0u64; n];
    for c in counts {
        for (o, x) in out.iter_mut().zip(c) {
            *o += x;
        }
    }
    Ok(out)
}

/// Betweenness centrality by Brandes' algorithm (*A faster algorithm for
/// betweenness centrality*, 2001) over the directed simple graph, edges
/// unweighted, normalized as NetworkX's `betweenness_centrality` is (by
/// `1 / ((n − 1)(n − 2))`); with `samples` > 0 from that many sources
/// chosen at random (seeded), scaled by `n / samples`.
pub fn betweenness(g: &Csr, samples: usize, seed: u64) -> Result<Vec<f64>> {
    let n = g.n;
    let out = simple_out(g);
    let sources: Vec<u32> = if samples == 0 || samples >= n {
        (0..n as u32).collect()
    } else {
        // A partial shuffle: the first `samples` of a random order.
        let mut all: Vec<u32> = (0..n as u32).collect();
        let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
        for i in 0..samples {
            x = crate::kernels::mix(x);
            let j = i + (x % (n - i) as u64) as usize;
            all.swap(i, j);
        }
        all.truncate(samples);
        all
    };
    let total = parts(sources.len(), |r| -> Result<Vec<f64>> {
        let mut bc = vec![0f64; n];
        let mut sigma = vec![0f64; n];
        let mut dist = vec![-1i64; n];
        let mut delta = vec![0f64; n];
        let mut order: Vec<u32> = Vec::with_capacity(n);
        let mut queue = std::collections::VecDeque::new();
        for &s in &sources[r] {
            for &v in &order {
                sigma[v as usize] = 0.0;
                dist[v as usize] = -1;
                delta[v as usize] = 0.0;
            }
            order.clear();
            sigma[s as usize] = 1.0;
            dist[s as usize] = 0;
            queue.push_back(s);
            while let Some(v) = queue.pop_front() {
                order.push(v);
                for &w in &out[v as usize] {
                    let w = w as usize;
                    if dist[w] < 0 {
                        dist[w] = dist[v as usize] + 1;
                        queue.push_back(w as u32);
                    }
                    if dist[w] == dist[v as usize] + 1 {
                        sigma[w] += sigma[v as usize];
                    }
                }
            }
            // Dependencies back from the farthest: a vertex's successors
            // (out-neighbours one hop farther) are done before it.
            for &v in order.iter().rev() {
                let v = v as usize;
                for &w in &out[v] {
                    let w = w as usize;
                    if dist[w] == dist[v] + 1 {
                        delta[v] += sigma[v] / sigma[w] * (1.0 + delta[w]);
                    }
                }
                if v != s as usize {
                    bc[v] += delta[v];
                }
            }
        }
        Ok(bc)
    });
    let mut bc = vec![0f64; n];
    for part in total {
        for (b, x) in bc.iter_mut().zip(part?) {
            *b += x;
        }
    }
    crate::budget::charge_work((sources.len() as u64).saturating_mul(g.edges() as u64 + 1))?;
    if n > 2 {
        let mut scale = 1.0 / ((n - 1) * (n - 2)) as f64;
        if samples > 0 && samples < n {
            scale *= n as f64 / samples as f64;
        }
        for b in &mut bc {
            *b *= scale;
        }
    }
    Ok(bc)
}

/// The Jaccard similarity of vertices' neighbourhoods (the graph read as
/// undirected and simple): for each vertex the `top` others sharing a
/// neighbour with it, most similar first (ties by vertex), as `(vertex,
/// other, |N(u) ∩ N(v)| / |N(u) ∪ N(v)|)`.
pub fn similarity(g: &Csr, top: usize) -> Result<Vec<(u32, u32, f64)>> {
    let ns = neighbours(g);
    let n = g.n;
    crate::budget::charge_work(ns.iter().map(|x| (x.len() * x.len()) as u64).sum())?;
    Ok(parts(n, |r| {
        let mut common = vec![0u32; n];
        let mut touched: Vec<u32> = Vec::new();
        let mut out = Vec::new();
        for u in r {
            for &w in &ns[u] {
                for &v in &ns[w as usize] {
                    if v as usize != u {
                        if common[v as usize] == 0 {
                            touched.push(v);
                        }
                        common[v as usize] += 1;
                    }
                }
            }
            let mut found: Vec<(f64, u32)> = touched
                .iter()
                .map(|&v| {
                    let c = common[v as usize] as f64;
                    (
                        c / (ns[u].len() as f64 + ns[v as usize].len() as f64 - c),
                        v,
                    )
                })
                .collect();
            for &v in &touched {
                common[v as usize] = 0;
            }
            touched.clear();
            found.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            found.truncate(top);
            out.extend(found.into_iter().map(|(j, v)| (u as u32, v, j)));
        }
        out
    })
    .concat())
}

/// The vertices read: each one's input and key, and per input and list
/// of referenced columns, the vertices by their values.
struct Vertices {
    keys: Vec<(usize, Vec<Value>)>,
    by: Vec<Vec<KeyMap>>,
}

/// Vertices by the values of their referenced columns: one integer (the
/// usual key) hashed as itself, without encoding it; others encoded.
#[derive(Clone, Default)]
struct KeyMap {
    ints: FastMap<i64, u32>,
    other: FastMap<Vec<u8>, u32>,
}

impl KeyMap {
    fn insert(&mut self, vals: &[Value], id: u32) {
        match vals {
            [Value::Int(i)] => {
                self.ints.insert(*i, id);
            }
            _ => {
                if let Some(k) = encoded(vals) {
                    self.other.insert(k, id);
                }
            }
        }
    }

    fn get(&self, vals: &[Value]) -> Option<u32> {
        match vals {
            [Value::Int(i)] => self.ints.get(i).copied(),
            _ => encoded(vals).and_then(|k| self.other.get(&k).copied()),
        }
    }
}

fn encoded(vals: &[Value]) -> Option<Vec<u8>> {
    if vals.iter().any(Value::is_null) {
        return None;
    }
    Some(crate::encoding::encode_key(vals))
}

/// The call's rows: `inputs` are its vertex inputs' rows, then its edge
/// inputs'.
pub fn run<'a>(
    inputs: Vec<Rows<'a>>,
    run: &'a GraphRun,
    ctx: &'a Ctx<'a>,
    outer: Option<&'a Env<'a>>,
) -> Result<Rows<'a>> {
    let mut inputs = inputs.into_iter();
    let mut vs = Vertices {
        keys: Vec::new(),
        by: Vec::new(),
    };
    for (i, vi) in run.vertices.iter().enumerate() {
        let mut by: Vec<KeyMap> = vec![KeyMap::default(); vi.refs.len()];
        for row in inputs
            .next()
            .ok_or_else(|| Error::internal("a graph's input"))?
        {
            let row = row?;
            let id = u32::try_from(vs.keys.len())
                .map_err(|_| Error::program_limit("a graph of more than 4,294,967,295 vertices"))?;
            for (j, refs) in vi.refs.iter().enumerate() {
                if let [c] = refs[..] {
                    by[j].insert(std::slice::from_ref(&row[c]), id);
                } else {
                    let vals: Vec<Value> = refs.iter().map(|&c| row[c].clone()).collect();
                    by[j].insert(&vals, id);
                }
            }
            vs.keys.push((i, row[..vi.key].to_vec()));
        }
        vs.by.push(by);
    }
    let mut edges: Vec<(u32, u32)> = Vec::new();
    let mut weights: Vec<f64> = Vec::new();
    for ei in &run.edges {
        let w = ei.width;
        for row in inputs
            .next()
            .ok_or_else(|| Error::internal("a graph's input"))?
        {
            let mut row = row?;
            let weight = if ei.weight {
                match row.pop() {
                    Some(Value::Null) | None => continue, // no weight: no edge
                    Some(v) => Some(number(&v).ok_or_else(|| {
                        Error::type_mismatch("an edge's weight must be a number")
                    })?),
                }
            } else {
                None
            };
            let end = |(v, j): (usize, usize), vals: &[Value]| vs.by[v][j].get(vals);
            if let (Some(s), Some(d)) = (end(ei.source, &row[..w]), end(ei.destination, &row[w..]))
            {
                edges.push((s, d));
                if let Some(x) = weight {
                    if x.is_nan() || x < 0.0 {
                        return Err(Error::invalid_parameter(format!(
                            "{}'s weights must be 0 or more, not {x}",
                            run.algorithm.name()
                        )));
                    }
                    weights.push(x);
                }
            }
        }
    }
    let mut opt: HashMap<&str, f64> = HashMap::new();
    let mut keys: HashMap<&str, Value> = HashMap::new();
    for (name, e) in &run.options {
        let v = e.eval(&env(&Vec::new(), ctx, outer))?;
        let kind = run
            .algorithm
            .options()
            .iter()
            .find(|(n, _)| n == name)
            .map(|o| o.1);
        if kind == Some(Opt::Key) {
            keys.insert(name.as_str(), v);
            continue;
        }
        if v.is_null() {
            continue;
        }
        let x = number(&v).ok_or_else(|| {
            Error::invalid_parameter(format!(
                "{}'s {name} must be a number",
                run.algorithm.name()
            ))
        })?;
        opt.insert(name.as_str(), x);
    }
    let option = |name: &str| -> f64 {
        opt.get(name).copied().unwrap_or_else(|| {
            run.algorithm
                .options()
                .iter()
                .find_map(|(n, o)| match o {
                    Opt::Number(d) if *n == name => Some(*d),
                    _ => None,
                })
                .unwrap_or(0.0)
        })
    };
    let count = |name: &str| -> Result<usize> {
        let x = option(name);
        if !(0.0..=1e12).contains(&x) || x.fract() != 0.0 {
            return Err(Error::invalid_parameter(format!(
                "{}'s {name} must be a whole number of 0 or more",
                run.algorithm.name()
            )));
        }
        Ok(x as usize)
    };
    let g = Csr::new(vs.keys.len(), &edges);
    // The vertex `v` as a row's two columns.
    let key_text = run.key_text;
    let vertex = |v: u32| -> [Value; 2] {
        let (i, key) = &vs.keys[v as usize];
        let id = if key_text {
            Value::Text(key.iter().map(Value::render).collect::<Vec<_>>().join(", "))
        } else {
            key.first().cloned().unwrap_or(Value::Null)
        };
        [Value::Text(run.vertices[*i].element.clone()), id]
    };
    let per_vertex = |vals: Vec<Value>| -> Vec<Row> {
        vals.into_iter()
            .enumerate()
            .map(|(v, x)| {
                let mut row: Row = vertex(v as u32).into();
                row.push(x);
                row
            })
            .collect()
    };
    let rows: Vec<Row> = match run.algorithm {
        Algorithm::PageRank => {
            let damping = option("damping");
            let tolerance = option("tolerance");
            if !(0.0..=1.0).contains(&damping) || tolerance < 0.0 {
                return Err(Error::invalid_parameter(
                    "graph_pagerank takes a damping in [0, 1] and a tolerance of 0 or more",
                ));
            }
            let r = pagerank(&g, damping, count("iterations")?, tolerance)?;
            per_vertex(r.into_iter().map(Value::Float).collect())
        }
        Algorithm::Components => per_vertex(
            components(&g)?
                .into_iter()
                .map(|c| Value::Int(c as i64))
                .collect(),
        ),
        Algorithm::Degrees => (0..g.n)
            .map(|v| {
                let mut row: Row = vertex(v as u32).into();
                row.push(Value::Int(g.inn(v).len() as i64));
                row.push(Value::Int(g.out(v).len() as i64));
                row
            })
            .collect(),
        Algorithm::Triangles => per_vertex(
            triangles(&g)?
                .into_iter()
                .map(|c| Value::Int(c as i64))
                .collect(),
        ),
        Algorithm::Betweenness => {
            let b = betweenness(&g, count("samples")?, option("seed").to_bits())?;
            per_vertex(b.into_iter().map(Value::Float).collect())
        }
        Algorithm::Communities => {
            let resolution = option("resolution");
            if resolution.is_nan() || resolution <= 0.0 {
                return Err(Error::invalid_parameter(
                    "graph_communities' resolution must be more than 0",
                ));
            }
            let c = crate::leiden::communities(&g, resolution, option("seed").to_bits())?;
            per_vertex(c.into_iter().map(|c| Value::Int(c as i64)).collect())
        }
        Algorithm::Similarity => {
            let mut out = Vec::new();
            for (u, v, j) in similarity(&g, count("top")?)? {
                let mut row: Row = vertex(u).into();
                row.extend(vertex(v));
                row.push(Value::Float(j));
                out.push(row);
            }
            out
        }
        Algorithm::ShortestPaths => {
            // A vertex by its key's value, in any vertex table of one key
            // column.
            let find = |name: &str| -> Option<u32> {
                let v = std::slice::from_ref(keys.get(name)?);
                run.vertices
                    .iter()
                    .enumerate()
                    .filter(|(_, vi)| vi.key == 1)
                    .find_map(|(i, _)| vs.by[i][0].get(v))
            };
            let target = keys.get("target").map(|_| find("target"));
            match (find("source"), target) {
                (None, _) | (_, Some(None)) => Vec::new(),
                (Some(s), t) => {
                    let t = t.flatten();
                    let (dist, prev) = if run.edges.iter().any(|e| e.weight) {
                        shortest_paths(&g, &weights, s, t)?
                    } else {
                        bfs(&g, s, t)?
                    };
                    let wanted = |v: usize| t.is_none_or(|t| t as usize == v);
                    (0..g.n)
                        .filter(|&v| dist[v].is_finite() && wanted(v))
                        .map(|v| {
                            let mut row: Row = vertex(v as u32).into();
                            row.push(Value::Float(dist[v]));
                            match prev[v] {
                                NONE => row.extend([Value::Null, Value::Null]),
                                p => row.extend(vertex(p)),
                            }
                            row
                        })
                        .collect()
                }
            }
        }
    };
    Ok(Box::new(rows.into_iter().map(Ok)))
}

/// A value as a number, if it is one.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        other => other.render().parse::<f64>().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagerank_as_defined() {
        // 0 -> 1, 0 -> 2, 1 -> 2, 2 -> 0, 3 -> 2 (3 has no in-edges).
        let g = Csr::new(4, &[(0, 1), (0, 2), (1, 2), (2, 0), (3, 2)]);
        let r = pagerank(&g, 0.85, 100, 1e-12).unwrap();
        // The definition iterated to convergence, independently (a plain
        // Python loop over the edge list).
        let want = [0.372_526_851, 0.195_823_912, 0.394_149_237, 0.037_5];
        for (a, b) in r.iter().zip(want) {
            assert!((a - b).abs() < 1e-6, "{r:?}");
        }
        assert!((r.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        // A dangling vertex gives its rank to all.
        let g = Csr::new(3, &[(0, 1), (1, 2)]);
        let r = pagerank(&g, 0.85, 100, 1e-12).unwrap();
        let want = [0.184_416_782, 0.341_171_047, 0.474_412_172];
        for (a, b) in r.iter().zip(want) {
            assert!((a - b).abs() < 1e-6, "{r:?}");
        }
    }

    /// Components by a plain union–find, to check Afforest against.
    fn by_union_find(n: usize, edges: &[(u32, u32)]) -> Vec<u64> {
        let mut p: Vec<usize> = (0..n).collect();
        fn find(p: &mut [usize], x: usize) -> usize {
            let mut r = x;
            while p[r] != r {
                r = p[r];
            }
            let mut y = x;
            while p[y] != r {
                let next = p[y];
                p[y] = r;
                y = next;
            }
            r
        }
        for &(a, b) in edges {
            let (ra, rb) = (find(&mut p, a as usize), find(&mut p, b as usize));
            p[ra.max(rb)] = ra.min(rb);
        }
        let mut number = HashMap::new();
        (0..n)
            .map(|v| {
                let r = find(&mut p, v);
                let k = number.len() as u64;
                *number.entry(r).or_insert(k)
            })
            .collect()
    }

    #[test]
    fn afforest_finds_the_components_a_union_find_does() {
        let mut x = 7u64;
        for trial in 0..60 {
            let n = 1 + trial * 37 % 9000;
            let m = (trial * 131) % (2 * n + 1);
            let edges: Vec<(u32, u32)> = (0..m)
                .map(|_| {
                    x = crate::kernels::mix(x);
                    ((x % n as u64) as u32, ((x >> 32) % n as u64) as u32)
                })
                .collect();
            let g = Csr::new(n, &edges);
            assert_eq!(
                components(&g).unwrap(),
                by_union_find(n, &edges),
                "trial {trial}"
            );
        }
        // One long chain, given backwards: many links each.
        let n = 50_000;
        let edges: Vec<(u32, u32)> = (1..n as u32).rev().map(|v| (v, v - 1)).collect();
        let g = Csr::new(n, &edges);
        assert!(components(&g).unwrap().iter().all(|&c| c == 0));
    }

    fn random_graph(n: usize, m: usize, seed: u64) -> Vec<(u32, u32)> {
        let mut x = seed;
        (0..m)
            .map(|_| {
                x = crate::kernels::mix(x);
                ((x % n as u64) as u32, ((x >> 32) % n as u64) as u32)
            })
            .collect()
    }

    /// All shortest-path lengths by Floyd–Warshall (hops or weights).
    fn floyd(n: usize, edges: &[(u32, u32)], w: &[f64]) -> Vec<Vec<f64>> {
        let mut d = vec![vec![f64::INFINITY; n]; n];
        for (v, row) in d.iter_mut().enumerate() {
            row[v] = 0.0;
        }
        for (i, &(a, b)) in edges.iter().enumerate() {
            let x = w.get(i).copied().unwrap_or(1.0);
            let slot = &mut d[a as usize][b as usize];
            *slot = slot.min(x);
        }
        for k in 0..n {
            for i in 0..n {
                for j in 0..n {
                    let via = d[i][k] + d[k][j];
                    if via < d[i][j] {
                        d[i][j] = via;
                    }
                }
            }
        }
        d
    }

    #[test]
    fn paths_are_shortest() {
        for trial in 0..30u64 {
            let n = 2 + (trial as usize * 7) % 60;
            let e = random_graph(n, n * (1 + trial as usize % 3), trial + 1);
            let w: Vec<f64> = (0..e.len())
                .map(|i| ((i as u64 * 2654435761 + trial) % 10) as f64)
                .collect();
            let g = Csr::new(n, &e);
            let hops = floyd(n, &e, &[]);
            let least = floyd(n, &e, &w);
            for s in 0..n.min(5) as u32 {
                let (d, prev) = bfs(&g, s, None).unwrap();
                let (dw, prevw) = dijkstra(&g, &Weighted::new(&g, &w), s, None).unwrap();
                for v in 0..n {
                    assert_eq!(d[v], hops[s as usize][v], "trial {trial} {s}->{v}");
                    assert_eq!(dw[v], least[s as usize][v], "trial {trial} {s}->{v}");
                    // The previous vertex is one step nearer.
                    if prev[v] != NONE {
                        assert_eq!(d[prev[v] as usize] + 1.0, d[v]);
                    }
                    if prevw[v] != NONE {
                        assert!(dw[prevw[v] as usize] <= dw[v]);
                    }
                }
                // A target stops early but is right.
                let t = (s as usize + 1) % n;
                assert_eq!(
                    bfs(&g, s, Some(t as u32)).unwrap().0[t],
                    hops[s as usize][t]
                );
            }
        }
        // A wide graph takes the bottom-up steps.
        let n = 20_000;
        let e = random_graph(n, n * 8, 99);
        let g = Csr::new(n, &e);
        let (d, _) = bfs(&g, 0, None).unwrap();
        let (dw, _) = dijkstra(&g, &Weighted::new(&g, &vec![1.0; e.len()]), 0, None).unwrap();
        assert_eq!(d, dw);
    }

    #[test]
    fn delta_stepping_is_dijkstra() {
        let cases: Vec<(usize, Vec<(u32, u32)>, u64)> = vec![
            (50, random_graph(50, 200, 1), 1),
            (2_000, random_graph(2_000, 10_000, 2), 2),
            (20_000, random_graph(20_000, 160_000, 3), 3),
            // A chain: many buckets, most of them far.
            (5_000, (0..4_999).map(|v| (v, v + 1)).collect(), 4),
        ];
        for (n, e, seed) in cases {
            let g = Csr::new(n, &e);
            // Real weights; small whole ones (ties); weights far apart.
            let kinds: [&dyn Fn(u64) -> f64; 3] = [
                &|x| (x % 1_000_000) as f64 / 1e6 + 1e-6,
                &|x| (1 + x % 4) as f64,
                &|x| if x % 50 == 0 { 1000.0 } else { 0.5 },
            ];
            for (k, kind) in kinds.iter().enumerate() {
                let mut x = seed * 7 + k as u64;
                let w: Vec<f64> = e
                    .iter()
                    .map(|_| {
                        x = crate::kernels::mix(x);
                        kind(x)
                    })
                    .collect();
                let to = Weighted::new(&g, &w);
                // (WASI has no threads.)
                let counts: &[usize] = if cfg!(target_os = "wasi") {
                    &[1]
                } else {
                    &[1, 2, 4]
                };
                for &threads in counts {
                    for s in [0u32, (n / 2) as u32] {
                        let want = dijkstra(&g, &to, s, None).unwrap();
                        let got = delta_stepping(&g, &to, s, None, threads)
                            .unwrap()
                            .expect("positive weights");
                        let bits = |d: &[f64]| d.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                        assert_eq!(bits(&got.0), bits(&want.0), "n {n} kind {k} t {threads}");
                        assert_eq!(got.1, want.1, "n {n} kind {k} t {threads}");
                        let t = ((s as usize + n / 3) % n) as u32;
                        let want = dijkstra(&g, &to, s, Some(t)).unwrap();
                        let got = delta_stepping(&g, &to, s, Some(t), threads)
                            .unwrap()
                            .expect("positive weights");
                        assert_eq!(got.0[t as usize].to_bits(), want.0[t as usize].to_bits());
                        assert_eq!(got.1[t as usize], want.1[t as usize]);
                    }
                }
            }
        }
    }

    #[test]
    fn triangles_betweenness_and_similarity_as_brute_force() {
        for trial in 0..20u64 {
            let n = 3 + (trial as usize * 5) % 40;
            let e = random_graph(n, n * 2, trial + 7);
            let g = Csr::new(n, &e);
            let mut adj = vec![vec![false; n]; n];
            for &(a, b) in &e {
                if a != b {
                    adj[a as usize][b as usize] = true;
                    adj[b as usize][a as usize] = true;
                }
            }
            // Triangles: every triple.
            let t = triangles(&g).unwrap();
            for v in 0..n {
                let mut c = 0;
                for a in 0..n {
                    for b in a + 1..n {
                        if adj[v][a] && adj[v][b] && adj[a][b] {
                            c += 1;
                        }
                    }
                }
                assert_eq!(t[v], c, "trial {trial} vertex {v}");
            }
            // Jaccard: every pair sharing a neighbour.
            let sim = similarity(&g, usize::MAX).unwrap();
            for &(u, v, j) in &sim {
                let (u, v) = (u as usize, v as usize);
                let both = (0..n).filter(|&w| adj[u][w] && adj[v][w]).count() as f64;
                let any = (0..n).filter(|&w| adj[u][w] || adj[v][w]).count() as f64;
                assert!((j - both / any).abs() < 1e-12);
            }
            let pairs = (0..n)
                .flat_map(|u| (0..n).map(move |v| (u, v)))
                .filter(|&(u, v)| u != v && (0..n).any(|w| adj[u][w] && adj[v][w]))
                .count();
            assert_eq!(sim.len(), pairs);
            // Betweenness: shortest paths through each vertex, counted.
            let mut simple: Vec<(u32, u32)> = e.clone();
            simple.sort_unstable();
            simple.dedup();
            let d = floyd(n, &simple, &[]);
            // The number of shortest paths from s to t, by dynamic programming.
            let mut sigma = vec![vec![0f64; n]; n];
            for s in 0..n {
                let mut order: Vec<usize> = (0..n).filter(|&v| d[s][v].is_finite()).collect();
                order.sort_by(|&a, &b| d[s][a].total_cmp(&d[s][b]));
                sigma[s][s] = 1.0;
                for &v in &order {
                    for &(a, b) in &simple {
                        if b as usize == v && a != b && d[s][a as usize] + 1.0 == d[s][v] {
                            sigma[s][v] += sigma[s][a as usize];
                        }
                    }
                }
            }
            let bc = betweenness(&g, 0, 1).unwrap();
            for v in 0..n {
                let mut x = 0.0;
                for s in 0..n {
                    for t in 0..n {
                        if s == v || t == v || s == t || !d[s][t].is_finite() {
                            continue;
                        }
                        if d[s][v] + d[v][t] == d[s][t] {
                            x += sigma[s][v] * sigma[v][t] / sigma[s][t];
                        }
                    }
                }
                if n > 2 {
                    x /= ((n - 1) * (n - 2)) as f64;
                }
                assert!(
                    (bc[v] - x).abs() < 1e-9,
                    "trial {trial} vertex {v}: {} {x}",
                    bc[v]
                );
            }
        }
        // Sampled: every source sampled is the whole.
        let e = random_graph(30, 90, 3);
        let g = Csr::new(30, &e);
        assert_eq!(
            betweenness(&g, 30, 5).unwrap(),
            betweenness(&g, 0, 5).unwrap()
        );
        let half = betweenness(&g, 15, 5).unwrap();
        assert!(half.iter().all(|x| x.is_finite() && *x >= 0.0));
    }

    #[test]
    fn the_csr_holds_both_directions() {
        let g = Csr::new(3, &[(0, 1), (0, 1), (2, 0)]);
        assert_eq!(g.out(0), &[1, 1]);
        assert_eq!(g.inn(1), &[0, 0]);
        assert_eq!(g.inn(0), &[2]);
        assert_eq!(g.out(1), &[] as &[u32]);
        assert_eq!(g.edges(), 3);
    }
}
