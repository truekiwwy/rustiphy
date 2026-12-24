//! Deterministic Louvain community detection on the undirected projection of the graph.

use std::collections::HashMap;

use petgraph::stable_graph::NodeIndex;
use petgraph::visit::{EdgeRef, IntoEdgeReferences, NodeIndexable};

use crate::graph::CodeGraph;

const MAX_PASSES: usize = 64;

/// Community label per node. Nodes are visited in id order and labels are
/// numbered by first appearance, so the result depends only on graph content,
/// not on insertion history.
pub fn detect(g: &CodeGraph) -> HashMap<NodeIndex, u32> {
    let graph = g.graph();
    let order: Vec<NodeIndex> = g.nodes_by_id().collect();
    let mut pos = vec![usize::MAX; graph.node_bound()];
    for (i, n) in order.iter().enumerate() {
        pos[n.index()] = i;
    }
    // An endpoint outside `order` has no position: such an edge is left out
    // rather than indexed with `usize::MAX`.
    let mut edges: Vec<(usize, usize, f64)> = graph
        .edge_references()
        .filter(|e| e.source() != e.target())
        .filter_map(|e| {
            let (a, b) = (pos[e.source().index()], pos[e.target().index()]);
            (a != usize::MAX && b != usize::MAX).then_some((a, b, 1.0))
        })
        .collect();
    edges.sort_unstable_by_key(|&(a, b, _)| (a, b));
    let labels = louvain(order.len(), &edges);
    order.into_iter().zip(labels).collect()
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
        for e in &mut edges {
            let (a, b) = (comm[e.0], comm[e.1]);
            (e.0, e.1) = (a.min(b), a.max(b));
        }
        edges.sort_unstable_by_key(|&(a, b, _)| (a, b));
        edges.dedup_by(|cur, kept| {
            let same = (cur.0, cur.1) == (kept.0, kept.1);
            if same {
                kept.2 += cur.2;
            }
            same
        });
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
    // CSR adjacency: neighbours of `i` are `adj[start[i]..start[i + 1]]`, in edge order.
    let mut start = vec![0usize; n + 1];
    for &(a, b, _) in edges {
        start[a + 1] += 1;
        if a != b {
            start[b + 1] += 1;
        }
    }
    for i in 0..n {
        start[i + 1] += start[i];
    }
    let mut fill = start.clone();
    let mut adj = vec![(0usize, 0.0f64); start[n]];
    let mut degree = vec![0.0; n];
    for &(a, b, w) in edges {
        adj[fill[a]] = (b, w);
        fill[a] += 1;
        if a != b {
            adj[fill[b]] = (a, w);
            fill[b] += 1;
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
            for &(j, w) in &adj[start[i]..start[i + 1]] {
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

/// Dense relabeling by first appearance. Labels must be below `labels.len()`.
fn renumber(labels: &[usize]) -> (Vec<usize>, usize) {
    let mut map = vec![usize::MAX; labels.len()];
    let mut next = 0;
    let dense = labels
        .iter()
        .map(|&l| {
            if map[l] == usize::MAX {
                map[l] = next;
                next += 1;
            }
            map[l]
        })
        .collect();
    (dense, next)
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
            crate::lang::Lang::PYTHON,
            "def a():\n    b()\ndef b():\n    a()\n",
        )
        .unwrap();
        let g = CodeGraph::build(&[facts]);
        assert_eq!(g.communities().len(), g.graph().node_count());
        assert_eq!(detect(&g), *g.communities());
    }
}
