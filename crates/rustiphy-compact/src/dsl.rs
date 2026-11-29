//! Line-oriented graph format for LLM context.
//!
//! ```text
//! # META: repo=r | nodes=12/8441 | edges=18 | tokens=412/1500 | truncated=3
//! # COMMUNITIES
//! c0: auth, session, token
//! # NODES (id|kind|comm|loc|sig)
//! n0|fn|c0|src/auth.rs:42-78|pub fn verify_token(t: &str) -> Result<Claims>
//! # EDGES
//! n0 -> n2 [calls]
//! ```
//!
//! Node and community ids are local aliases numbered in output order, so long
//! stable ids never repeat in the edge list.

use std::collections::{BTreeMap, HashMap};

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;
use rustiphy_core::{CodeGraph, EdgeKind, Node, NodeKind};

use crate::tokens::count_tokens;

/// Section headers, emitted in this order.
pub(crate) const COMMUNITIES_HEADER: &str = "# COMMUNITIES";
pub(crate) const EDGES_HEADER: &str = "# EDGES";

/// Cached one-line descriptions, shown when present.
#[derive(Debug, Clone, Default)]
pub struct Summaries {
    /// Node id -> sentence.
    pub nodes: HashMap<String, String>,
    /// Community label -> short domain name.
    pub communities: HashMap<u32, String>,
}

impl Summaries {
    pub fn node(&self, g: &CodeGraph, ix: NodeIndex) -> Option<&str> {
        self.nodes.get(&g.graph()[ix].id).map(String::as_str)
    }

    pub fn community(&self, c: u32) -> Option<&str> {
        self.communities.get(&c).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct Header<'a> {
    pub repo: &'a str,
    pub total_nodes: usize,
    /// Shown as `tokens=used/budget` when set.
    pub budget: Option<usize>,
    pub truncated: usize,
}

/// Short kind names used in the `kind` column.
pub fn kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::File => "file",
        NodeKind::Module => "mod",
        NodeKind::Function => "fn",
        NodeKind::Method => "method",
        NodeKind::Struct => "struct",
        NodeKind::Class => "class",
        NodeKind::Enum => "enum",
        NodeKind::Trait => "trait",
        NodeKind::Interface => "iface",
        NodeKind::Type => "type",
    }
}

/// Up to three most frequent module names per community, e.g. `auth, session`.
pub fn community_labels(g: &CodeGraph) -> HashMap<u32, String> {
    let graph = g.graph();
    let mut counts: HashMap<u32, BTreeMap<&str, usize>> = HashMap::new();
    for (&ix, &c) in g.communities() {
        let module = g
            .index_of(&graph[ix].path)
            .map_or(graph[ix].path.as_str(), |f| graph[f].name.as_str());
        *counts.entry(c).or_default().entry(module).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(c, names)| {
            let mut ranked: Vec<(&str, usize)> = names.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let top: Vec<&str> = ranked.into_iter().take(3).map(|(n, _)| n).collect();
            (c, top.join(", "))
        })
        .collect()
}

pub(crate) fn nodes_header(with_summary: bool) -> &'static str {
    if with_summary {
        "# NODES (id|kind|comm|loc|sig|sum)"
    } else {
        "# NODES (id|kind|comm|loc|sig)"
    }
}

pub(crate) fn community_line(alias: usize, label: &str, summary: Option<&str>) -> String {
    match summary {
        Some(sum) => format!("c{alias}: {label} | {sum}"),
        None => format!("c{alias}: {label}"),
    }
}

/// `sum` is appended only to nodes that have one; the header announces the column.
pub(crate) fn node_line(
    g: &CodeGraph,
    ix: NodeIndex,
    alias: usize,
    comm_alias: usize,
    summary: Option<&str>,
) -> String {
    let n = &g.graph()[ix];
    let mut line = format!(
        "n{alias}|{}|c{comm_alias}|{}:{}-{}|{}",
        kind_label(n.kind),
        n.path,
        n.start_line,
        n.end_line,
        escape(&signature(n))
    );
    if let Some(sum) = summary {
        line.push('|');
        line.push_str(&escape(sum));
    }
    line
}

/// Methods are prefixed with their owner (`Foo::fn new() -> Self`, `Repo.def save(self)`),
/// since `Self` and generic names mean nothing on their own.
pub fn signature(n: &Node) -> String {
    if n.kind != NodeKind::Method {
        return n.signature.clone();
    }
    let owner = ["::", "."].into_iter().find_map(|sep| {
        let parent = n.qualified_name.strip_suffix(&n.name)?.strip_suffix(sep)?;
        Some((parent.rsplit(sep).next()?, sep))
    });
    match owner {
        Some((owner, sep)) if !owner.is_empty() => format!("{owner}{sep}{}", n.signature),
        _ => n.signature.clone(),
    }
}

pub(crate) fn edge_line(from: usize, to: usize, kind: EdgeKind) -> String {
    format!("n{from} -> n{to} [{}]", kind.as_str())
}

/// Column separators inside free text would shift the columns.
pub(crate) fn escape(text: &str) -> String {
    text.replace('|', "\\|")
}

/// Edges between the given nodes as `(from alias, to alias, kind)`, sorted.
pub(crate) fn internal_edges(
    g: &CodeGraph,
    alias: &HashMap<NodeIndex, usize>,
) -> Vec<(usize, usize, EdgeKind)> {
    let mut out: Vec<(usize, usize, EdgeKind)> = alias
        .iter()
        .flat_map(|(&ix, &a)| {
            g.graph()
                .edges_directed(ix, Direction::Outgoing)
                .filter_map(move |e| alias.get(&e.target()).map(|&b| (a, b, *e.weight())))
        })
        .collect();
    out.sort_unstable();
    out
}

/// Renders `nodes` (in output order) with every edge between them. The META
/// line reports the exact token count of the whole output, itself included.
pub fn render(
    g: &CodeGraph,
    nodes: &[NodeIndex],
    header: &Header,
    summaries: &Summaries,
) -> String {
    let labels = community_labels(g);
    let alias: HashMap<NodeIndex, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let with_summary = nodes.iter().any(|&n| summaries.node(g, n).is_some());

    let mut comm_alias: HashMap<u32, usize> = HashMap::new();
    let mut comm_lines = Vec::new();
    let mut node_lines = Vec::with_capacity(nodes.len());
    for (i, &ix) in nodes.iter().enumerate() {
        let c = g.communities().get(&ix).copied().unwrap_or_default();
        let next = comm_alias.len();
        let ca = *comm_alias.entry(c).or_insert_with(|| {
            comm_lines.push(community_line(
                next,
                labels.get(&c).map_or("", String::as_str),
                summaries.community(c),
            ));
            next
        });
        node_lines.push(node_line(g, ix, i, ca, summaries.node(g, ix)));
    }
    let edges = internal_edges(g, &alias);

    let mut body = String::new();
    for line in std::iter::once(COMMUNITIES_HEADER.to_owned())
        .chain(comm_lines)
        .chain(std::iter::once(nodes_header(with_summary).to_owned()))
        .chain(node_lines)
        .chain(std::iter::once(EDGES_HEADER.to_owned()))
        .chain(edges.iter().map(|&(a, b, k)| edge_line(a, b, k)))
    {
        body.push_str(&line);
        body.push('\n');
    }

    let meta = |tokens: usize| {
        let tokens = match header.budget {
            Some(b) => format!("{tokens}/{b}"),
            None => tokens.to_string(),
        };
        format!(
            "# META: repo={} | nodes={}/{} | edges={} | tokens={tokens} | truncated={}\n",
            header.repo,
            nodes.len(),
            header.total_nodes,
            edges.len(),
            header.truncated
        )
    };
    self_counting(&body, meta)
}

/// Prepends `meta(tokens)` where `tokens` is the count of the whole result.
/// The count depends on its own digits, so iterate to the fixed point
/// (two rounds in practice).
pub(crate) fn self_counting(body: &str, meta: impl Fn(usize) -> String) -> String {
    let mut tokens = count_tokens(body);
    let mut out = String::new();
    for _ in 0..4 {
        out = meta(tokens) + body;
        let actual = count_tokens(&out);
        if actual == tokens {
            break;
        }
        tokens = actual;
    }
    out
}

/// The same nodes and edges as `render`, as Graphify-style JSON. Used as the
/// baseline that the DSL is measured against.
pub fn render_json(g: &CodeGraph, nodes: &[NodeIndex]) -> String {
    let graph = g.graph();
    let alias: HashMap<NodeIndex, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let node_values: Vec<serde_json::Value> = nodes
        .iter()
        .map(|&ix| {
            let n = &graph[ix];
            serde_json::json!({
                "id": n.id,
                "kind": n.kind,
                "name": n.name,
                "qualified_name": n.qualified_name,
                "path": n.path,
                "start_line": n.start_line,
                "end_line": n.end_line,
                "signature": n.signature,
                "community": g.communities().get(&ix),
            })
        })
        .collect();
    let edge_values: Vec<serde_json::Value> = internal_edges(g, &alias)
        .into_iter()
        .map(|(a, b, k)| {
            serde_json::json!({
                "source": graph[nodes[a]].id,
                "target": graph[nodes[b]].id,
                "kind": k,
            })
        })
        .collect();
    serde_json::json!({ "nodes": node_values, "edges": edge_values }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture;

    #[test]
    fn test_dsl_compactness_vs_json() {
        let g = fixture();
        let nodes: Vec<NodeIndex> = g.nodes_by_id().collect();
        assert_eq!(nodes.len(), 50);
        let header = Header {
            repo: "fixture",
            total_nodes: nodes.len(),
            budget: None,
            truncated: 0,
        };
        let dsl = render(&g, &nodes, &header, &Summaries::default());
        let json = render_json(&g, &nodes);
        let (d, j) = (count_tokens(&dsl), count_tokens(&json));
        assert!(d * 2 <= j, "dsl {d} tokens vs json {j}");
        assert!(
            dsl.contains(&format!("tokens={d} |")),
            "{}",
            dsl.lines().next().unwrap()
        );
    }

    #[test]
    fn summary_column_appears_only_when_present() {
        let g = fixture();
        let nodes: Vec<NodeIndex> = g.nodes_by_id().take(2).collect();
        let header = Header {
            repo: "r",
            total_nodes: 50,
            budget: Some(100),
            truncated: 0,
        };
        let plain = render(&g, &nodes, &header, &Summaries::default());
        assert!(plain.contains("# NODES (id|kind|comm|loc|sig)\n"));
        let comm = g.communities()[&nodes[0]];
        let summaries = Summaries {
            nodes: HashMap::from([(g.graph()[nodes[1]].id.clone(), "Parses a | b".to_owned())]),
            communities: HashMap::from([(comm, "Request handling".to_owned())]),
        };
        let with = render(&g, &nodes, &header, &summaries);
        assert!(with.contains("# NODES (id|kind|comm|loc|sig|sum)\n"));
        assert!(with.contains("|Parses a \\| b\n"));
        assert!(with.contains(" | Request handling\n"), "{with}");
        // Only the node with a summary pays for the extra field.
        let first = with.lines().find(|l| l.starts_with("n0|")).unwrap();
        assert_eq!(first.matches('|').count(), 4, "{first}");
    }
}
