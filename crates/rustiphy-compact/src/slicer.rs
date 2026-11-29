//! Token-budgeted subgraph around seed symbols.
//!
//! Invariant: the returned DSL never exceeds `token_budget` (exact count),
//! unless even an empty slice does. Nodes enter in a total priority order, so
//! the same graph and query always give the same bytes.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;
use rustiphy_core::{CodeGraph, EdgeKind};

use crate::dsl::{self, Header};
use crate::tokens::count_tokens;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraversalDirection {
    #[default]
    Both,
    /// Follow incoming edges: who calls, imports or contains the seeds.
    Callers,
    /// Follow outgoing edges: what the seeds call, import or contain.
    Callees,
}

#[derive(Debug, Clone)]
pub struct SliceQuery {
    /// Ids, names, qualified names or file paths. Exact matches win, then
    /// case-insensitive suffix, then substring.
    pub seeds: Vec<String>,
    pub max_depth: usize,
    pub token_budget: usize,
    pub direction: TraversalDirection,
    /// Repository name for the META line.
    pub repo: String,
    /// Node id -> one-sentence summary, when known.
    pub summaries: HashMap<String, String>,
}

impl Default for SliceQuery {
    fn default() -> Self {
        Self {
            seeds: Vec::new(),
            max_depth: 2,
            token_budget: 1500,
            direction: TraversalDirection::Both,
            repo: String::new(),
            summaries: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SliceResult {
    pub dsl: String,
    /// Exact token count of `dsl`.
    pub tokens: usize,
    /// Included nodes in output order (`n0`, `n1`, ...).
    pub nodes: Vec<NodeIndex>,
    pub seeds: Vec<NodeIndex>,
    /// Seeds that matched nothing.
    pub unresolved: Vec<String>,
    /// Nodes reachable within `max_depth`, seeds included.
    pub candidates: usize,
    /// `candidates - nodes.len()`: left out by the budget.
    pub truncated_count: usize,
}

pub fn slice_subgraph(g: &CodeGraph, q: &SliceQuery) -> SliceResult {
    let mut seeds: Vec<NodeIndex> = Vec::new();
    let mut unresolved = Vec::new();
    for s in &q.seeds {
        let found = resolve_seed(g, s);
        if found.is_empty() {
            unresolved.push(s.clone());
        }
        for ix in found {
            if !seeds.contains(&ix) {
                seeds.push(ix);
            }
        }
    }
    let candidates = rank(g, &seeds, q.max_depth, q.direction);
    let total = candidates.len();
    let labels = dsl::community_labels(g);
    let with_summary = candidates
        .iter()
        .any(|&n| q.summaries.contains_key(&g.graph()[n].id));
    let header = |truncated: usize| Header {
        repo: &q.repo,
        total_nodes: g.graph().node_count(),
        budget: Some(q.token_budget),
        truncated,
    };

    // Exact per-line costs; the final render below checks the whole text.
    let worst_meta = format!(
        "# META: repo={} | nodes={total}/{} | edges={} | tokens={}/{} | truncated={total}\n",
        q.repo,
        g.graph().node_count(),
        g.graph().edge_count(),
        q.token_budget,
        q.token_budget
    );
    let mut used = count_tokens(&worst_meta)
        + count_tokens(&format!(
            "{}\n{}\n{}\n",
            dsl::COMMUNITIES_HEADER,
            dsl::nodes_header(with_summary),
            dsl::EDGES_HEADER
        ));
    let mut alias: HashMap<NodeIndex, usize> = HashMap::new();
    let mut comm_alias: HashMap<u32, usize> = HashMap::new();
    let mut included: Vec<NodeIndex> = Vec::new();
    for &v in &candidates {
        let c = g.communities().get(&v).copied().unwrap_or_default();
        let ca = comm_alias.get(&c).copied().unwrap_or(comm_alias.len());
        let mut cost = 1 + count_tokens(&dsl::node_line(
            g,
            v,
            included.len(),
            ca,
            with_summary.then(|| q.summaries.get(&g.graph()[v].id).map(String::as_str)),
        ));
        if !comm_alias.contains_key(&c) {
            cost += 1 + count_tokens(&dsl::community_line(
                ca,
                labels.get(&c).map_or("", String::as_str),
            ));
        }
        let me = included.len();
        for (from, to, kind) in edges_to_included(g, v, me, &alias) {
            cost += 1 + count_tokens(&dsl::edge_line(from, to, kind));
        }
        if used + cost > q.token_budget {
            break;
        }
        used += cost;
        comm_alias.insert(c, ca);
        alias.insert(v, me);
        included.push(v);
    }

    loop {
        let truncated = total - included.len();
        let text = dsl::render(g, &included, &header(truncated), &q.summaries);
        let tokens = count_tokens(&text);
        if tokens <= q.token_budget || included.is_empty() {
            return SliceResult {
                dsl: text,
                tokens,
                nodes: included,
                seeds,
                unresolved,
                candidates: total,
                truncated_count: truncated,
            };
        }
        // Per-line costs ignore tokens merging across lines; trim until it fits.
        included.pop();
    }
}

/// Edges a new node `v` (alias `me`) would add to the already included set.
fn edges_to_included(
    g: &CodeGraph,
    v: NodeIndex,
    me: usize,
    alias: &HashMap<NodeIndex, usize>,
) -> Vec<(usize, usize, EdgeKind)> {
    let graph = g.graph();
    let out = graph
        .edges_directed(v, Direction::Outgoing)
        .filter_map(|e| {
            let to = if e.target() == v {
                Some(me)
            } else {
                alias.get(&e.target()).copied()
            };
            to.map(|to| (me, to, *e.weight()))
        });
    let inc = graph
        .edges_directed(v, Direction::Incoming)
        .filter(|e| e.source() != v)
        .filter_map(|e| alias.get(&e.source()).map(|&from| (from, me, *e.weight())));
    out.chain(inc).collect()
}

fn resolve_seed(g: &CodeGraph, seed: &str) -> Vec<NodeIndex> {
    if let Some(ix) = g.index_of(seed) {
        return vec![ix];
    }
    let graph = g.graph();
    let exact: Vec<NodeIndex> = g
        .nodes_by_id()
        .filter(|&i| graph[i].name == seed || graph[i].qualified_name == seed)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let needle = seed.to_lowercase();
    let fuzzy = |pred: &dyn Fn(&str) -> bool| -> Vec<NodeIndex> {
        g.nodes_by_id()
            .filter(|&i| pred(&graph[i].id.to_lowercase()))
            .collect()
    };
    let suffix = fuzzy(&|id: &str| id.ends_with(&needle));
    if !suffix.is_empty() {
        return suffix;
    }
    fuzzy(&|id: &str| id.contains(&needle))
}

/// Calls and type relations say more about behavior than imports, and
/// containment says the least.
fn edge_rank(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Calls | EdgeKind::Implements | EdgeKind::Inherits => 0,
        EdgeKind::Imports => 1,
        EdgeKind::Contains => 2,
    }
}

/// Reachable nodes in priority order: distance, then best edge rank, then
/// degree (hubs first), then id.
fn rank(
    g: &CodeGraph,
    seeds: &[NodeIndex],
    max_depth: usize,
    dir: TraversalDirection,
) -> Vec<NodeIndex> {
    let graph = g.graph();
    let mut found: HashMap<NodeIndex, (usize, u8)> = seeds.iter().map(|&s| (s, (0, 0))).collect();
    let mut frontier: Vec<NodeIndex> = seeds.to_vec();
    for depth in 1..=max_depth {
        let mut next: BTreeMap<NodeIndex, u8> = BTreeMap::new();
        for &u in &frontier {
            let outgoing = matches!(dir, TraversalDirection::Both | TraversalDirection::Callees)
                .then(|| {
                    graph
                        .edges_directed(u, Direction::Outgoing)
                        .map(|e| (e.target(), *e.weight()))
                })
                .into_iter()
                .flatten();
            let incoming = matches!(dir, TraversalDirection::Both | TraversalDirection::Callers)
                .then(|| {
                    graph
                        .edges_directed(u, Direction::Incoming)
                        .map(|e| (e.source(), *e.weight()))
                })
                .into_iter()
                .flatten();
            for (v, kind) in outgoing.chain(incoming) {
                if !found.contains_key(&v) {
                    let r = next.entry(v).or_insert(u8::MAX);
                    *r = (*r).min(edge_rank(kind));
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next.keys().copied().collect();
        found.extend(next.into_iter().map(|(v, r)| (v, (depth, r))));
    }
    let degree = |v: NodeIndex| {
        graph.edges_directed(v, Direction::Outgoing).count()
            + graph.edges_directed(v, Direction::Incoming).count()
    };
    let seed_set: HashSet<NodeIndex> = seeds.iter().copied().collect();
    let mut out: Vec<(usize, u8, Reverse<usize>, &str, NodeIndex)> = found
        .into_iter()
        .map(|(v, (d, r))| (d, r, Reverse(degree(v)), graph[v].id.as_str(), v))
        .collect();
    out.sort_unstable();
    debug_assert!(
        out.iter()
            .take(seed_set.len())
            .all(|x| seed_set.contains(&x.4))
    );
    out.into_iter().map(|x| x.4).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture;

    fn query(seed: &str, budget: usize) -> SliceQuery {
        SliceQuery {
            seeds: vec![seed.to_owned()],
            token_budget: budget,
            repo: "fixture".to_owned(),
            ..SliceQuery::default()
        }
    }

    #[test]
    fn test_slicer_respects_token_budget() {
        let g = fixture();
        let unbounded = slice_subgraph(&g, &query("handle_request_2_4", 1_000_000));
        assert_eq!(unbounded.truncated_count, 0);
        let reachable = unbounded.nodes.len();
        assert!(reachable > 10, "{reachable}");

        for budget in [200, 500, 1500] {
            let r = slice_subgraph(&g, &query("handle_request_2_4", budget));
            assert!(r.tokens <= budget, "{} > {budget}", r.tokens);
            assert_eq!(count_tokens(&r.dsl), r.tokens);
            assert_eq!(r.nodes[0], r.seeds[0], "seed first");
            assert_eq!(r.candidates, reachable);
            assert_eq!(r.truncated_count, reachable - r.nodes.len());
            assert!(
                r.dsl.starts_with(&format!(
                    "# META: repo=fixture | nodes={}/50 |",
                    r.nodes.len()
                )),
                "{}",
                r.dsl
            );
            let meta = r.dsl.lines().next().unwrap();
            let tail = format!(
                "tokens={}/{budget} | truncated={}",
                r.tokens, r.truncated_count
            );
            assert!(meta.ends_with(&tail), "{meta}");
        }
        let small = slice_subgraph(&g, &query("handle_request_2_4", 200));
        let large = slice_subgraph(&g, &query("handle_request_2_4", 1500));
        assert!(small.nodes.len() < large.nodes.len());
        assert_eq!(large.nodes[..small.nodes.len()], small.nodes[..]);
    }

    #[test]
    fn test_slicer_determinism() {
        let a = slice_subgraph(&fixture(), &query("handle_request_1_0", 500));
        let b = slice_subgraph(&fixture(), &query("handle_request_1_0", 500));
        assert_eq!(a.dsl.as_bytes(), b.dsl.as_bytes());
    }

    #[test]
    fn depth_and_direction_bound_the_walk() {
        let g = fixture();
        let only_seed = SliceQuery {
            max_depth: 0,
            ..query("handle_request_0_0", 1500)
        };
        assert_eq!(slice_subgraph(&g, &only_seed).nodes.len(), 1);

        let callees = SliceQuery {
            max_depth: 1,
            direction: TraversalDirection::Callees,
            ..query("handle_request_0_0", 1500)
        };
        let names: Vec<String> = slice_subgraph(&g, &callees)
            .nodes
            .iter()
            .map(|&i| g.graph()[i].name.clone())
            .collect();
        assert_eq!(
            names,
            // Both at distance 1 via calls; the busier node comes first.
            [
                "handle_request_0_0",
                "handle_request_1_0",
                "handle_request_0_1"
            ]
        );
    }

    #[test]
    fn seeds_match_exact_then_fuzzy() {
        let g = fixture();
        assert_eq!(resolve_seed(&g, "src/services/module_3.rs").len(), 1);
        assert_eq!(resolve_seed(&g, "handle_request_3_3").len(), 1);
        assert_eq!(resolve_seed(&g, "MODULE_3.RS#HANDLE_REQUEST_3_3").len(), 1);
        // A file node is named after its module, so this is an exact match.
        assert_eq!(resolve_seed(&g, "module_4").len(), 1);
        assert_eq!(resolve_seed(&g, "REQUEST_4_").len(), 9);
        let r = slice_subgraph(&g, &query("no_such_symbol", 500));
        assert_eq!(r.unresolved, ["no_such_symbol"]);
        assert!(r.nodes.is_empty());
    }
}
