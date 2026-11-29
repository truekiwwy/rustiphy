//! Deterministic Louvain community detection on the undirected projection of the graph.

use std::collections::{BTreeMap, HashMap};

use petgraph::stable_graph::NodeIndex;
use petgraph::visit::{EdgeRef, IntoEdgeReferences};

use crate::graph::CodeGraph;

const MAX_PASSES: usize = 64;

/// Community label per node. Labels are dense, numbered by first appearance
/// in node order, so identical graphs get identical labels.
pub fn communities(g: &CodeGraph) -> HashMap<NodeIndex, u32> {
    let order: Vec<NodeIndex> = g.graph().node_indices().collect();
    let pos: HashMap<NodeIndex, usize> = order.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let edges: Vec<(usize, usize, f64)> = g
        .graph()
        .edge_references()
        .filter(|e| e.source() != e.target())
        .map(|e| (pos[&e.source()], pos[&e.target()], 1.0))
        .collect();
    order.into_iter().zip(louvain(pos.len(), &edges)).collect()
}

/// Multi-level Louvain over `n` nodes. Returns one label per node.
pub fn louvain(n: usize, edges: &[(usize, usize, f64)]) -> Vec<u32> {
    let mut membership: Vec<usize> = (0..n).collect();
    let mut size = n;
    let mut edges = edges.to_vec();
    loop {
        let (comm, count) = one_level(size, &edges);
        if count == size {
            break;
        }
        for m in &mut membership {
            *m = comm[*m];
        }
        let mut merged: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        for &(a, b, w) in &edges {
            let (ca, cb) = (comm[a], comm[b]);
            *merged.entry((ca.min(cb), ca.max(cb))).or_default() += w;
        }
        edges = merged.into_iter().map(|((a, b), w)| (a, b, w)).collect();
        size = count;
    }
    renumber(&membership)
        .0
        .into_iter()
        .map(|c| c as u32)
        .collect()
}

/// One local-moving phase. Returns dense community ids and their count.
fn one_level(n: usize, edges: &[(usize, usize, f64)]) -> (Vec<usize>, usize) {
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut degree = vec![0.0; n];
    for &(a, b, w) in edges {
        adj[a].push((b, w));
        if a != b {
            adj[b].push((a, w));
        }
        degree[a] += w;
        degree[b] += w;
    }
    let m2: f64 = degree.iter().sum();
    if m2 == 0.0 {
        return ((0..n).collect(), n);
    }
    let mut comm: Vec<usize> = (0..n).collect();
    let mut total = degree.clone();
    let mut weight_to = vec![0.0; n];
    let mut touched = Vec::new();

    for _ in 0..MAX_PASSES {
        let mut moved = false;
        for i in 0..n {
            for &(j, w) in &adj[i] {
                if j == i {
                    continue;
                }
                let c = comm[j];
                if weight_to[c] == 0.0 {
                    touched.push(c);
                }
                weight_to[c] += w;
            }
            let own = comm[i];
            total[own] -= degree[i];
            let gain = |c: usize| weight_to[c] - total[c] * degree[i] / m2;
            let mut best = own;
            let mut best_gain = gain(own);
            for &c in &touched {
                // Strict improvement keeps ties on the current community, which guarantees termination.
                if gain(c) > best_gain + 1e-12 {
                    best = c;
                    best_gain = gain(c);
                }
            }
            total[best] += degree[i];
            if best != own {
                comm[i] = best;
                moved = true;
            }
            for &c in &touched {
                weight_to[c] = 0.0;
            }
            touched.clear();
        }
        if !moved {
            break;
        }
    }
    renumber(&comm)
}

fn renumber(labels: &[usize]) -> (Vec<usize>, usize) {
    let mut map = HashMap::new();
    let dense = labels
        .iter()
        .map(|&l| {
            let next = map.len();
            *map.entry(l).or_insert(next)
        })
        .collect();
    (dense, map.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clique(nodes: std::ops::Range<usize>) -> Vec<(usize, usize, f64)> {
        let v: Vec<usize> = nodes.collect();
        v.iter()
            .flat_map(|&a| v.iter().filter(move |&&b| b > a).map(move |&b| (a, b, 1.0)))
            .collect()
    }

    #[test]
    fn splits_two_cliques_joined_by_one_edge() {
        let mut edges = clique(0..5);
        edges.extend(clique(5..10));
        edges.push((4, 5, 1.0));
        let labels = louvain(10, &edges);
        assert_eq!(labels, [0, 0, 0, 0, 0, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn isolated_nodes_keep_their_own_community() {
        assert_eq!(louvain(3, &[]), [0, 1, 2]);
        assert_eq!(louvain(4, &[(0, 1, 1.0)]), [0, 0, 1, 2]);
    }

    #[test]
    fn labels_cover_every_graph_node() {
        let facts = crate::extract::extract(
            "a.py",
            crate::lang::Lang::Python,
            "def a():\n    b()\ndef b():\n    a()\n",
        )
        .unwrap();
        let g = CodeGraph::build(&[facts]);
        let labels = communities(&g);
        assert_eq!(labels.len(), g.graph().node_count());
    }
}
