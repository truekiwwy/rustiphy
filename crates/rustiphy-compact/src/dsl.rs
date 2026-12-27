//! Line-oriented graph formats for LLM context.
//!
//! Compact, the default: nodes grouped by file, edges by source or target. Containment
//! is left out since the grouping and the method owners already show it.
//!
//! ```text
//! # META: repo=r | nodes=2/8441 | edges=1 | tokens=80/900 | truncated=3
//! # NODES (file, then: id lines sig)
//! src/auth.rs
//!  0 42-78 pub fn verify_token(t: &str) -> Result<Claims>
//!  1 80-95 fn decode(t: &str) -> Claims
//! # EDGES (from>to, to<from)
//! calls
//!  0>1
//! ```
//!
//! Verbose:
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

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;
use rustiphy_core::{CodeGraph, EdgeKind, Node, NodeKind};

use crate::tokens::count_tokens;

/// Section headers, emitted in this order.
pub(crate) const COMMUNITIES_HEADER: &str = "# COMMUNITIES";
pub(crate) const EDGES_HEADER: &str = "# EDGES";
pub(crate) const COMPACT_NODES_HEADER: &str = "# NODES (file, then: id lines sig)";
pub(crate) const COMPACT_EDGES_HEADER: &str = "# EDGES (from>to, to<from)";

/// Longer signatures are cut in the compact format; the skeleton has them in full.
const COMPACT_SIGNATURE_CHARS: usize = 120;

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
        NodeKind::Const => "const",
        NodeKind::Macro => "macro",
        NodeKind::Route => "route",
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
    let label = escape(label);
    match summary {
        Some(sum) => format!("c{alias}: {label} | {}", escape(sum)),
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
        escape(&n.path),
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

/// A node under its file's line. The kind is spelled out only without a signature.
pub(crate) fn compact_node_line(
    g: &CodeGraph,
    ix: NodeIndex,
    alias: usize,
    summary: Option<&str>,
) -> String {
    let n = &g.graph()[ix];
    let sig = signature(n);
    let sig = match sig.char_indices().nth(COMPACT_SIGNATURE_CHARS) {
        Some((cut, _)) => format!("{}...", sig[..cut].trim_end_matches('.')),
        None if sig.is_empty() => kind_label(n.kind).to_owned(),
        None => sig,
    };
    let mut line = format!(" {alias} {}-{} {sig}", n.start_line, n.end_line);
    if let Some(sum) = summary {
        line.push_str(" | ");
        line.push_str(sum);
    }
    line
}

/// Column separators and line breaks inside free text would shift the columns or start
/// a new row, so `|` becomes `\|` and control characters become escapes like `\n`.
/// Every free-text field written to the DSL (paths, ids, labels, signatures, summaries)
/// goes through here.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '|' => out.push_str("\\|"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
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

    with_meta(&body, header, nodes.len(), edges.len())
}

/// Same nodes as [`render`] in the compact format.
pub fn render_compact(
    g: &CodeGraph,
    nodes: &[NodeIndex],
    header: &Header,
    summaries: &Summaries,
) -> String {
    let mut files: Vec<(&str, Vec<String>)> = Vec::new();
    let mut file_pos: HashMap<&str, usize> = HashMap::new();
    for (i, &ix) in nodes.iter().enumerate() {
        let path = g.graph()[ix].path.as_str();
        let at = match file_pos.entry(path) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) => {
                files.push((path, Vec::new()));
                *e.insert(files.len() - 1)
            }
        };
        files[at]
            .1
            .push(compact_node_line(g, ix, i, summaries.node(g, ix)));
    }
    let alias: HashMap<NodeIndex, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let mut by_kind: BTreeMap<EdgeKind, Vec<(usize, usize)>> = BTreeMap::new();
    for (from, to, kind) in internal_edges(g, &alias) {
        if kind != EdgeKind::Contains {
            by_kind.entry(kind).or_default().push((from, to));
        }
    }
    let edge_count = by_kind.values().map(Vec::len).sum();

    let mut lines = vec![COMPACT_NODES_HEADER.to_owned()];
    for (path, rows) in files {
        lines.push(escape(path));
        lines.extend(rows);
    }
    if edge_count > 0 {
        lines.push(COMPACT_EDGES_HEADER.to_owned());
    }
    for (kind, edges) in by_kind {
        lines.push(kind.as_str().to_owned());
        lines.extend(edge_rows(&edges));
    }
    let body = lines.join("\n") + "\n";
    with_meta(&body, header, nodes.len(), edge_count)
}

/// ` 0>1,2` rows, or ` 1<0,3` when grouping by target takes fewer rows.
fn edge_rows(edges: &[(usize, usize)]) -> Vec<String> {
    let mut by_source: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut by_target: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (from, to) in edges {
        by_source.entry(*from).or_default().push(to.to_string());
        by_target.entry(*to).or_default().push(from.to_string());
    }
    let (rows, arrow) = if by_target.len() < by_source.len() {
        (by_target, '<')
    } else {
        (by_source, '>')
    };
    rows.into_iter()
        .map(|(one, many)| format!(" {one}{arrow}{}", many.join(",")))
        .collect()
}

fn with_meta(body: &str, header: &Header, nodes: usize, edges: usize) -> String {
    self_counting(body, |tokens| {
        let tokens = match header.budget {
            Some(b) => format!("{tokens}/{b}"),
            None => tokens.to_string(),
        };
        format!(
            "# META: repo={} | nodes={}/{} | edges={} | tokens={tokens} | truncated={}\n",
            header.repo, nodes, header.total_nodes, edges, header.truncated
        )
    })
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
    fn compact_is_smaller_than_verbose() {
        let g = fixture();
        let nodes: Vec<NodeIndex> = g.nodes_by_id().collect();
        let header = Header {
            repo: "fixture",
            total_nodes: nodes.len(),
            budget: None,
            truncated: 0,
        };
        let summaries = Summaries {
            nodes: HashMap::from([(g.graph()[nodes[1]].id.clone(), "Handles it".to_owned())]),
            ..Summaries::default()
        };
        let compact = render_compact(&g, &nodes, &header, &summaries);
        let verbose = render(&g, &nodes, &header, &summaries);
        let (c, v) = (count_tokens(&compact), count_tokens(&verbose));
        assert!(c * 10 <= v * 7, "compact {c} vs verbose {v}");
        assert!(compact.contains(&format!("tokens={c} |")), "{compact}");
        // Every node is listed once, each path once.
        for ix in &nodes {
            let n = &g.graph()[*ix];
            assert!(n.kind == NodeKind::File || compact.contains(&format!("fn {}(", n.name)));
        }
        assert_eq!(compact.matches("src/services/module_3.rs\n").count(), 1);
        assert!(compact.contains("\nsrc/services/module_0.rs\n 0 1-9 file\n 1 1-1 pub fn"));
        assert!(compact.contains(" | Handles it\n"));
        assert!(
            compact.contains("\n# EDGES (from>to, to<from)\ncalls\n 1>2,11\n"),
            "{compact}"
        );
        assert!(!compact.contains("contains"));
    }

    #[test]
    fn escape_keeps_rows_on_one_line_and_columns_intact() {
        assert_eq!(escape("plain text"), "plain text");
        assert_eq!(escape("a|b"), "a\\|b");
        assert_eq!(escape("a\nb\r\tc\u{1b}"), "a\\nb\\r\\tc\\u{1b}");
    }

    #[test]
    fn awkward_paths_do_not_break_the_row_format() {
        let g = crate::test_support::fixture_with_awkward_paths();
        let nodes: Vec<NodeIndex> = g.nodes_by_id().collect();
        let header = Header {
            repo: "r",
            total_nodes: nodes.len(),
            budget: None,
            truncated: 0,
        };
        let verbose = render(&g, &nodes, &header, &Summaries::default());
        let row = verbose
            .lines()
            .find(|l| l.contains("|fn|") && l.contains("a\\|b.rs"))
            .unwrap_or_else(|| panic!("{verbose}"));
        assert!(row.contains("|a\\|b.rs:1-1|pub fn f()"), "{row}");
        // Five columns: the escaped `|` in the path is not a separator.
        assert_eq!(row.replace("\\|", "").matches('|').count(), 4, "{row}");
        let newline_row = verbose
            .lines()
            .find(|l| l.contains("|fn|") && l.contains("c\\nd.rs"))
            .unwrap_or_else(|| panic!("{verbose}"));
        assert!(
            newline_row.contains("|c\\nd.rs:1-1|pub fn g()"),
            "{newline_row}"
        );
        assert!(!verbose.contains("\nd.rs"), "{verbose}");

        let compact = render_compact(&g, &nodes, &header, &Summaries::default());
        assert!(compact.contains("\na\\|b.rs\n"), "{compact}");
        assert!(compact.contains("\nc\\nd.rs\n"), "{compact}");
        assert!(!compact.contains("\nd.rs\n"), "{compact}");
    }

    #[test]
    fn edge_rows_group_by_the_shorter_side() {
        assert_eq!(edge_rows(&[(0, 1), (0, 2), (3, 1)]), [" 0>1,2", " 3>1"]);
        assert_eq!(edge_rows(&[(1, 0), (2, 0), (3, 0)]), [" 0<1,2,3"]);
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
