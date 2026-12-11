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
use crate::types::{DataType, Row, Value};

/// A graph algorithm a [`GraphRun`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    /// `graph_pagerank`.
    PageRank,
    /// `graph_components`: weakly connected.
    Components,
    /// `graph_degrees`.
    Degrees,
}

impl Algorithm {
    /// By its function's name.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "graph_pagerank" => Self::PageRank,
            "graph_components" => Self::Components,
            "graph_degrees" => Self::Degrees,
            _ => return None,
        })
    }

    /// Its function's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::PageRank => "graph_pagerank",
            Self::Components => "graph_components",
            Self::Degrees => "graph_degrees",
        }
    }

    /// Its options (besides `vertices` and `edges`), each with its default.
    pub fn options(self) -> &'static [(&'static str, f64)] {
        match self {
            Self::PageRank => &[
                ("damping", 0.85),
                ("iterations", 100.0),
                ("tolerance", 1e-6),
            ],
            Self::Components | Self::Degrees => &[],
        }
    }

    /// Its columns after the vertex's table and key.
    pub fn columns(self) -> Vec<(&'static str, DataType)> {
        match self {
            Self::PageRank => vec![("rank", DataType::Float)],
            Self::Components => vec![("component", DataType::BigInt)],
            Self::Degrees => vec![
                ("in_degree", DataType::BigInt),
                ("out_degree", DataType::BigInt),
            ],
        }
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
        2 + self.algorithm.columns().len()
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
/// are `out[out_at[v]..out_at[v + 1]]`, its in-neighbours likewise.
pub struct Csr {
    /// Vertices.
    pub n: usize,
    out_at: Vec<usize>,
    out: Vec<u32>,
    in_at: Vec<usize>,
    inn: Vec<u32>,
}

impl Csr {
    /// From `edges` (parallel edges kept, each counting).
    pub fn new(n: usize, edges: &[(u32, u32)]) -> Self {
        let place = |key: &dyn Fn(&(u32, u32)) -> (u32, u32)| {
            let mut at = vec![0usize; n + 1];
            for e in edges {
                at[key(e).0 as usize + 1] += 1;
            }
            for v in 0..n {
                at[v + 1] += at[v];
            }
            let mut next = at.clone();
            let mut to = vec![0u32; edges.len()];
            for e in edges {
                let (a, b) = key(e);
                to[next[a as usize]] = b;
                next[a as usize] += 1;
            }
            (at, to)
        };
        let (out_at, out) = place(&|&(s, d)| (s, d));
        let (in_at, inn) = place(&|&(s, d)| (d, s));
        Csr {
            n,
            out_at,
            out,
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

/// The vertices read: each one's input and key, and per input and list
/// of referenced columns, the vertices by their encoded values.
struct Vertices {
    keys: Vec<(usize, Vec<Value>)>,
    by: Vec<Vec<HashMap<Vec<u8>, u32>>>,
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
        let mut by: Vec<HashMap<Vec<u8>, u32>> = vec![HashMap::new(); vi.refs.len()];
        for row in inputs
            .next()
            .ok_or_else(|| Error::internal("a graph's input"))?
        {
            let row = row?;
            let id = u32::try_from(vs.keys.len())
                .map_err(|_| Error::program_limit("a graph of more than 4,294,967,295 vertices"))?;
            for (j, refs) in vi.refs.iter().enumerate() {
                let vals: Vec<Value> = refs.iter().map(|&c| row[c].clone()).collect();
                if let Some(k) = encoded(&vals) {
                    by[j].insert(k, id);
                }
            }
            vs.keys.push((i, row[..vi.key].to_vec()));
        }
        vs.by.push(by);
    }
    let mut edges: Vec<(u32, u32)> = Vec::new();
    for ei in &run.edges {
        let w = ei.width;
        for row in inputs
            .next()
            .ok_or_else(|| Error::internal("a graph's input"))?
        {
            let row = row?;
            let end = |(v, j): (usize, usize), vals: &[Value]| {
                encoded(vals).and_then(|k| vs.by[v][j].get(&k).copied())
            };
            if let (Some(s), Some(d)) = (end(ei.source, &row[..w]), end(ei.destination, &row[w..]))
            {
                edges.push((s, d));
            }
        }
    }
    let mut opt = HashMap::new();
    for (name, e) in &run.options {
        let v = e.eval(&env(&Vec::new(), ctx, outer))?;
        let x = match v {
            Value::Int(i) => i as f64,
            Value::Float(f) => f,
            Value::Null => continue,
            other => match other.render().parse::<f64>() {
                Ok(f) => f,
                Err(_) => {
                    return Err(Error::invalid_parameter(format!(
                        "{}'s {name} must be a number",
                        run.algorithm.name()
                    )));
                }
            },
        };
        opt.insert(name.as_str(), x);
    }
    let option = |name: &str| -> f64 {
        opt.get(name).copied().unwrap_or_else(|| {
            run.algorithm
                .options()
                .iter()
                .find(|(n, _)| *n == name)
                .map_or(0.0, |&(_, d)| d)
        })
    };
    let g = Csr::new(vs.keys.len(), &edges);
    drop(edges);
    let values: Vec<Vec<Value>> = match run.algorithm {
        Algorithm::PageRank => {
            let damping = option("damping");
            let iterations = option("iterations");
            let tolerance = option("tolerance");
            if !(0.0..=1.0).contains(&damping) || iterations < 0.0 || tolerance < 0.0 {
                return Err(Error::invalid_parameter(
                    "graph_pagerank takes a damping in [0, 1], iterations and a tolerance of 0 or more",
                ));
            }
            pagerank(&g, damping, iterations as usize, tolerance)?
                .into_iter()
                .map(|r| vec![Value::Float(r)])
                .collect()
        }
        Algorithm::Components => components(&g)?
            .into_iter()
            .map(|c| vec![Value::Int(c as i64)])
            .collect(),
        Algorithm::Degrees => (0..g.n)
            .map(|v| {
                vec![
                    Value::Int(g.inn(v).len() as i64),
                    Value::Int(g.out(v).len() as i64),
                ]
            })
            .collect(),
    };
    let key_text = run.key_text;
    let out = vs
        .keys
        .into_iter()
        .zip(values)
        .map(move |((i, key), vals)| {
            let id = if key_text {
                Value::Text(key.iter().map(Value::render).collect::<Vec<_>>().join(", "))
            } else {
                key.into_iter().next().unwrap_or(Value::Null)
            };
            let mut row: Row = Vec::with_capacity(2 + vals.len());
            row.push(Value::Text(run.vertices[i].element.clone()));
            row.push(id);
            row.extend(vals);
            Ok(row)
        });
    Ok(Box::new(out.collect::<Vec<_>>().into_iter()))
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
