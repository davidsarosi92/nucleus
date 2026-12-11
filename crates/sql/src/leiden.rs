// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Communities by the Leiden algorithm (Traag, Waltman & van Eck, *From
//! Louvain to Leiden: guaranteeing well-connected communities*, Scientific
//! Reports 2019; PLAN.md §M17 GR2), written from the paper: modularity
//! with a resolution `γ` over the graph read as undirected (parallel
//! edges adding weight), each level three phases —
//!
//! 1. *fast local moving*: vertices taken from a queue (in a random
//!    order), each moved to the neighbouring community it gains most by
//!    (or a new one), its neighbours outside that community queued again;
//! 2. *refinement*: within each community, from singletons, a vertex well
//!    connected to its community merged into a well-connected
//!    subcommunity it gains by, chosen at random in proportion to
//!    `exp(gain / θ)` — so each community found is connected;
//! 3. *aggregation*: the refined subcommunities become the next level's
//!    vertices, the first phase's communities their starting partition;
//!
//! until every community is one vertex.  Seeded: the same graph and seed
//! give the same communities.

use crate::error::Result;
use crate::graph_algo::Csr;

/// The randomness of the refinement's choices (the paper's `θ`).
const THETA: f64 = 0.01;

/// The most levels (each at least halves nothing only when stuck).
const LEVELS: usize = 64;

/// An undirected weighted graph: each vertex's neighbours other than
/// itself with the edges' weight, its loops' weight, its degree.
struct Net {
    adj: Vec<Vec<(u32, f64)>>,
    loops: Vec<f64>,
    k: Vec<f64>,
}

impl Net {
    fn of(g: &Csr) -> Net {
        let n = g.n;
        let mut adj = Vec::with_capacity(n);
        let mut loops = vec![0f64; n];
        let mut k = vec![0f64; n];
        for v in 0..n {
            let mut ns: Vec<u32> = Vec::with_capacity(g.out(v).len() + g.inn(v).len());
            for &u in g.out(v) {
                if u as usize == v {
                    loops[v] += 1.0;
                } else {
                    ns.push(u);
                }
            }
            ns.extend(g.inn(v).iter().copied().filter(|&u| u as usize != v));
            ns.sort_unstable();
            let mut merged: Vec<(u32, f64)> = Vec::new();
            for u in ns {
                match merged.last_mut() {
                    Some((x, w)) if *x == u => *w += 1.0,
                    _ => merged.push((u, 1.0)),
                }
            }
            k[v] = merged.iter().map(|&(_, w)| w).sum::<f64>() + 2.0 * loops[v];
            adj.push(merged);
        }
        Net { adj, loops, k }
    }

    fn n(&self) -> usize {
        self.adj.len()
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = crate::kernels::mix(self.0.wrapping_add(0x9e37_79b9_7f4a_7c15));
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn order(&mut self, n: usize) -> Vec<u32> {
        let mut o: Vec<u32> = (0..n as u32).collect();
        for i in (1..n).rev() {
            o.swap(i, self.below(i + 1));
        }
        o
    }
}

/// `ids` renumbered from 0 in the order each first appears; their count.
fn renumber(ids: &mut [u32]) -> usize {
    let mut number = vec![u32::MAX; ids.len()];
    let mut next = 0u32;
    for x in ids.iter_mut() {
        let slot = &mut number[*x as usize];
        if *slot == u32::MAX {
            *slot = next;
            next += 1;
        }
        *x = *slot;
    }
    next as usize
}

/// Phase 1: each vertex to the community it gains most by, until none
/// moves.  Whether any did.
fn move_fast(net: &Net, part: &mut [u32], gamma: f64, two_m: f64, rng: &mut Rng) -> Result<bool> {
    let n = net.n();
    let mut tot = vec![0f64; n];
    let mut count = vec![0u32; n];
    for v in 0..n {
        tot[part[v] as usize] += net.k[v];
        count[part[v] as usize] += 1;
    }
    let mut empty: Vec<u32> = (0..n as u32).filter(|&c| count[c as usize] == 0).collect();
    let mut queue: std::collections::VecDeque<u32> = rng.order(n).into();
    let mut queued = vec![true; n];
    let mut w_to = vec![0f64; n];
    let mut seen = vec![false; n];
    let mut touched: Vec<u32> = Vec::new();
    let mut moved = false;
    let mut steps = 0u64;
    while let Some(v) = queue.pop_front() {
        let v = v as usize;
        queued[v] = false;
        steps += net.adj[v].len() as u64 + 1;
        if steps > 1 << 16 {
            crate::budget::charge_work(steps)?;
            steps = 0;
        }
        let kv = net.k[v];
        let c0 = part[v];
        for &(u, w) in &net.adj[v] {
            let c = part[u as usize];
            if !seen[c as usize] {
                seen[c as usize] = true;
                touched.push(c);
            }
            w_to[c as usize] += w;
        }
        tot[c0 as usize] -= kv;
        count[c0 as usize] -= 1;
        let gain = |c: u32, tot: &[f64]| w_to[c as usize] - gamma * kv * tot[c as usize] / two_m;
        let mut best = c0;
        let mut best_gain = gain(c0, &tot);
        for &c in &touched {
            let g = gain(c, &tot);
            if g > best_gain + 1e-12 {
                best = c;
                best_gain = g;
            }
        }
        // Alone in a community of its own gains 0.
        if best_gain < -1e-12 && count[c0 as usize] > 0 {
            while let Some(c) = empty.pop() {
                if count[c as usize] == 0 && c != c0 {
                    best = c;
                    break;
                }
            }
        }
        part[v] = best;
        tot[best as usize] += kv;
        count[best as usize] += 1;
        if count[c0 as usize] == 0 {
            empty.push(c0);
        }
        for &c in &touched {
            w_to[c as usize] = 0.0;
            seen[c as usize] = false;
        }
        touched.clear();
        if best != c0 {
            moved = true;
            for &(u, _) in &net.adj[v] {
                if part[u as usize] != best && !queued[u as usize] {
                    queued[u as usize] = true;
                    queue.push_back(u);
                }
            }
        }
    }
    crate::budget::charge_work(steps)?;
    Ok(moved)
}

/// Phase 2: each community split into well-connected subcommunities,
/// merged from singletons.  Each vertex's subcommunity (a vertex's id).
fn refine(net: &Net, part: &[u32], gamma: f64, two_m: f64, rng: &mut Rng) -> Result<Vec<u32>> {
    let n = net.n();
    let mut refined: Vec<u32> = (0..n as u32).collect();
    let mut tot_r = net.k.clone();
    let mut size_r = vec![1u32; n];
    let mut tot_c = vec![0f64; n];
    for v in 0..n {
        tot_c[part[v] as usize] += net.k[v];
    }
    // Each subcommunity's edges to the rest of its community.
    let mut ext: Vec<f64> = (0..n)
        .map(|v| {
            net.adj[v]
                .iter()
                .filter(|&&(u, _)| part[u as usize] == part[v])
                .map(|&(_, w)| w)
                .sum()
        })
        .collect();
    let mut w_to = vec![0f64; n];
    let mut seen = vec![false; n];
    let mut touched: Vec<u32> = Vec::new();
    let mut choices: Vec<(u32, f64)> = Vec::new();
    for v in rng.order(n) {
        let v = v as usize;
        if refined[v] as usize != v || size_r[v] != 1 {
            continue; // merged already, or merged into
        }
        let c = part[v] as usize;
        let kv = net.k[v];
        if ext[v] < gamma * kv * (tot_c[c] - kv) / two_m {
            continue; // not well connected to its community
        }
        for &(u, w) in &net.adj[v] {
            if part[u as usize] as usize != c {
                continue;
            }
            let r = refined[u as usize];
            if !seen[r as usize] {
                seen[r as usize] = true;
                touched.push(r);
            }
            w_to[r as usize] += w;
        }
        choices.clear();
        choices.push((v as u32, 0.0)); // staying alone
        for &r in &touched {
            let ri = r as usize;
            let well = ext[ri] >= gamma * tot_r[ri] * (tot_c[c] - tot_r[ri]) / two_m;
            let gain = w_to[ri] - gamma * kv * tot_r[ri] / two_m;
            if well && gain >= 0.0 {
                choices.push((r, gain));
            }
        }
        let top = choices.iter().map(|&(_, g)| g).fold(0.0, f64::max);
        let weights: Vec<f64> = choices
            .iter()
            .map(|&(_, g)| ((g - top) / THETA).exp())
            .collect();
        let mut pick = rng.unit() * weights.iter().sum::<f64>();
        let mut chosen = choices[0].0;
        for (&(r, _), &w) in choices.iter().zip(&weights) {
            chosen = r;
            if pick < w {
                break;
            }
            pick -= w;
        }
        if chosen as usize != v {
            let r = chosen as usize;
            ext[r] = ext[r] + ext[v] - 2.0 * w_to[r];
            tot_r[r] += kv;
            size_r[r] += 1;
            size_r[v] = 0;
            refined[v] = chosen;
        }
        for &r in &touched {
            w_to[r as usize] = 0.0;
            seen[r as usize] = false;
        }
        touched.clear();
    }
    crate::budget::charge_work(n as u64)?;
    Ok(refined)
}

/// Phase 3: the graph of `group`'s groups (numbered `0..m`), and each
/// group's community in `part`.
fn aggregate(net: &Net, group: &[u32], m: usize, part: &[u32]) -> (Net, Vec<u32>) {
    let mut members: Vec<Vec<u32>> = vec![Vec::new(); m];
    for (v, &g) in group.iter().enumerate() {
        members[g as usize].push(v as u32);
    }
    let mut adj = Vec::with_capacity(m);
    let mut loops = vec![0f64; m];
    let mut k = vec![0f64; m];
    let mut next_part = vec![0u32; m];
    for (g, ms) in members.iter().enumerate() {
        let mut ns: Vec<(u32, f64)> = Vec::new();
        for &v in ms {
            let v = v as usize;
            k[g] += net.k[v];
            loops[g] += net.loops[v];
            next_part[g] = part[v];
            for &(u, w) in &net.adj[v] {
                let h = group[u as usize];
                if h as usize == g {
                    loops[g] += w / 2.0; // seen from both ends
                } else {
                    ns.push((h, w));
                }
            }
        }
        ns.sort_unstable_by_key(|&(h, _)| h);
        let mut merged: Vec<(u32, f64)> = Vec::new();
        for (h, w) in ns {
            match merged.last_mut() {
                Some((x, y)) if *x == h => *y += w,
                _ => merged.push((h, w)),
            }
        }
        adj.push(merged);
    }
    (Net { adj, loops, k }, next_part)
}

/// Each vertex's community, numbered from 0 in the order of each one's
/// first vertex.
pub fn communities(g: &Csr, resolution: f64, seed: u64) -> Result<Vec<u64>> {
    let mut net = Net::of(g);
    let n = g.n;
    let two_m: f64 = net.k.iter().sum();
    if two_m == 0.0 {
        return Ok((0..n as u64).collect());
    }
    let mut rng = Rng(seed);
    let mut member: Vec<u32> = (0..n as u32).collect();
    let mut part: Vec<u32> = (0..n as u32).collect();
    for _ in 0..LEVELS {
        move_fast(&net, &mut part, resolution, two_m, &mut rng)?;
        let found = renumber(&mut part);
        if found == net.n() {
            break; // each community one vertex
        }
        let mut refined = refine(&net, &part, resolution, two_m, &mut rng)?;
        let mut groups = renumber(&mut refined);
        if groups == net.n() {
            // Nothing merged: aggregate the communities themselves, so the
            // next level is smaller.
            refined.copy_from_slice(&part);
            groups = found;
        }
        let (next, next_part) = aggregate(&net, &refined, groups, &part);
        for m in &mut member {
            *m = refined[*m as usize];
        }
        net = next;
        part = next_part;
    }
    let mut out: Vec<u32> = member.iter().map(|&m| part[m as usize]).collect();
    renumber(&mut out);
    Ok(out.into_iter().map(u64::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Modularity of `c` on the undirected reading of `edges`.
    fn modularity(n: usize, edges: &[(u32, u32)], c: &[u64]) -> f64 {
        let mut k = vec![0f64; n];
        let mut inside = 0f64;
        for &(a, b) in edges {
            k[a as usize] += 1.0;
            k[b as usize] += 1.0;
            if c[a as usize] == c[b as usize] {
                inside += 1.0;
            }
        }
        let m = edges.len() as f64;
        let mut tot = std::collections::HashMap::<u64, f64>::new();
        for v in 0..n {
            *tot.entry(c[v]).or_default() += k[v];
        }
        inside / m - tot.values().map(|t| (t / (2.0 * m)).powi(2)).sum::<f64>()
    }

    fn cliques(count: usize, size: u32, ring: bool) -> Vec<(u32, u32)> {
        let mut e = Vec::new();
        for c in 0..count as u32 {
            for i in 0..size {
                for j in i + 1..size {
                    e.push((c * size + i, c * size + j));
                }
            }
            if ring || c + 1 < count as u32 {
                e.push((c * size, ((c + 1) % count as u32) * size + 1));
            }
        }
        e
    }

    /// Whether each community's vertices are connected among themselves.
    fn connected(n: usize, edges: &[(u32, u32)], c: &[u64]) -> bool {
        let g = Csr::new(n, edges);
        let mut seen = vec![false; n];
        let mut starts = std::collections::HashSet::new();
        for s in 0..n {
            if seen[s] {
                continue;
            }
            if !starts.insert(c[s]) {
                return false; // a second piece of a community
            }
            let mut stack = vec![s];
            seen[s] = true;
            while let Some(v) = stack.pop() {
                for &u in g.out(v).iter().chain(g.inn(v)) {
                    if !seen[u as usize] && c[u as usize] == c[v] {
                        seen[u as usize] = true;
                        stack.push(u as usize);
                    }
                }
            }
        }
        true
    }

    #[test]
    fn cliques_are_communities() {
        let e = cliques(2, 5, false);
        let c = communities(&Csr::new(10, &e), 1.0, 1).unwrap();
        assert_eq!(c, [0, 0, 0, 0, 0, 1, 1, 1, 1, 1]);
        let e = cliques(6, 5, true);
        let c = communities(&Csr::new(30, &e), 1.0, 7).unwrap();
        let want: Vec<u64> = (0..30).map(|v| v / 5).collect();
        assert_eq!(c, want);
    }

    #[test]
    fn planted_groups_are_found() {
        let (groups, size) = (4u32, 40u32);
        let n = (groups * size) as usize;
        let mut x = 11u64;
        let mut e = Vec::new();
        for a in 0..n as u32 {
            for b in a + 1..n as u32 {
                x = crate::kernels::mix(x);
                let p = if a / size == b / size { 0.4 } else { 0.005 };
                if ((x >> 11) as f64 / (1u64 << 53) as f64) < p {
                    e.push((a, b));
                }
            }
        }
        let c = communities(&Csr::new(n, &e), 1.0, 3).unwrap();
        let want: Vec<u64> = (0..n as u64).map(|v| v / size as u64).collect();
        assert_eq!(c, want);
        let planted = modularity(n, &e, &want);
        assert!(modularity(n, &e, &c) >= planted - 1e-9);
    }

    #[test]
    fn communities_are_connected_and_seeded() {
        let mut x = 5u64;
        for trial in 0..20u32 {
            let n = 50 + trial as usize * 37;
            let m = n * (1 + trial as usize % 4);
            let e: Vec<(u32, u32)> = (0..m)
                .map(|_| {
                    x = crate::kernels::mix(x);
                    ((x % n as u64) as u32, ((x >> 32) % n as u64) as u32)
                })
                .collect();
            let g = Csr::new(n, &e);
            let c = communities(&g, 1.0, u64::from(trial)).unwrap();
            assert!(connected(n, &e, &c), "trial {trial}");
            assert_eq!(c, communities(&g, 1.0, u64::from(trial)).unwrap());
            // Better than every vertex alone, and than one community.
            let q = modularity(n, &e, &c);
            assert!(q > 0.0, "trial {trial}: {q}");
        }
        // No edges: each vertex alone; a higher resolution, smaller ones.
        assert_eq!(communities(&Csr::new(3, &[]), 1.0, 1).unwrap(), [0, 1, 2]);
        let e = cliques(6, 5, true);
        let g = Csr::new(30, &e);
        let few = communities(&g, 0.05, 1).unwrap();
        assert!(few.iter().max() < Some(&5), "{few:?}");
    }
}
