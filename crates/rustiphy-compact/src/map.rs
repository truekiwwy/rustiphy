//! Repository-level views for agents: the architecture map and symbol search.

use std::collections::HashMap;

use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use rustiphy_core::{CodeGraph, Node, NodeKind};

use crate::dsl::{self, Summaries, escape, kind_label, self_counting, signature};
use crate::tokens::count_tokens;

const MAX_HUBS: usize = 20;

/// Largest communities with their modules and summaries, then the most
/// connected symbols, all within `token_budget` (exact count).
pub fn architecture_map(
    g: &CodeGraph,
    summaries: &Summaries,
    repo: &str,
    max_communities: usize,
    token_budget: usize,
) -> String {
    let graph = g.graph();
    let labels = dsl::community_labels(g);
    let mut sizes: HashMap<u32, usize> = HashMap::new();
    for &c in g.communities().values() {
        *sizes.entry(c).or_default() += 1;
    }
    let mut communities: Vec<(u32, usize)> = sizes.into_iter().collect();
    communities.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let total_communities = communities.len();
    communities.truncate(max_communities);
    let alias: HashMap<u32, usize> = communities
        .iter()
        .enumerate()
        .map(|(i, &(c, _))| (c, i))
        .collect();

    let community_lines: Vec<String> = communities
        .iter()
        .enumerate()
        .map(|(i, &(c, size))| {
            let mut line = format!("c{i}|{size}|{}", labels.get(&c).map_or("", String::as_str));
            if let Some(sum) = summaries.community(c) {
                line.push('|');
                line.push_str(&escape(sum));
            }
            line
        })
        .collect();
    let hub_lines: Vec<String> = hubs(g, MAX_HUBS)
        .into_iter()
        .map(|ix| {
            let n = &graph[ix];
            let comm = g
                .communities()
                .get(&ix)
                .and_then(|c| alias.get(c))
                .map_or_else(|| "-".to_owned(), |a| format!("c{a}"));
            format!(
                "{}|{}|{comm}|{}:{}-{}|{}",
                n.qualified_name,
                kind_label(n.kind),
                n.path,
                n.start_line,
                n.end_line,
                escape(&signature(n))
            )
        })
        .collect();

    let (mut shown_communities, mut shown_hubs) = (community_lines.len(), hub_lines.len());
    loop {
        let mut body = String::from("# COMMUNITIES (id|size|modules|sum)\n");
        for line in &community_lines[..shown_communities] {
            body.push_str(line);
            body.push('\n');
        }
        body.push_str("# HUBS (name|kind|comm|loc|sig)\n");
        for line in &hub_lines[..shown_hubs] {
            body.push_str(line);
            body.push('\n');
        }
        let out = self_counting(&body, |tokens| {
            format!(
                "# META: repo={repo} | nodes={} | edges={} | communities={shown_communities}/{total_communities} | tokens={tokens}/{token_budget}\n",
                graph.node_count(),
                graph.edge_count()
            )
        });
        if count_tokens(&out) <= token_budget || shown_communities + shown_hubs == 0 {
            return out;
        }
        // Drop hubs before communities: the map is about structure first.
        if shown_hubs > 0 {
            shown_hubs -= 1;
        } else {
            shown_communities -= 1;
        }
    }
}

/// Most connected symbols, files excluded, ties broken by id.
pub fn hubs(g: &CodeGraph, limit: usize) -> Vec<NodeIndex> {
    let graph = g.graph();
    let degree = |ix: NodeIndex| {
        graph.edges_directed(ix, Direction::Incoming).count()
            + graph.edges_directed(ix, Direction::Outgoing).count()
    };
    let mut all: Vec<(usize, NodeIndex)> = g
        .nodes_by_id()
        .filter(|&ix| graph[ix].kind != NodeKind::File)
        .map(|ix| (degree(ix), ix))
        .collect();
    // Stable sort keeps id order among equal degrees.
    all.sort_by_key(|&(degree, _)| std::cmp::Reverse(degree));
    all.into_iter().take(limit).map(|(_, ix)| ix).collect()
}

/// Case-insensitive search over names, qualified names and signatures.
/// Ranked: exact name, name prefix, qualified name substring, signature substring.
pub fn search_symbols(g: &CodeGraph, query: &str, kind: Option<&str>, limit: usize) -> String {
    let graph = g.graph();
    let needle = query.to_lowercase();
    let mut hits: Vec<(u8, NodeIndex)> = g
        .nodes_by_id()
        .filter(|&ix| kind.is_none_or(|k| kind_matches(&graph[ix], k)))
        .filter_map(|ix| rank(&graph[ix], &needle).map(|r| (r, ix)))
        .collect();
    hits.sort_by_key(|&(r, _)| r);
    let mut out = format!(
        "# SEARCH: query={query} | matches={} | shown={}\n# NODES (id|kind|lines|sig)\n",
        hits.len(),
        hits.len().min(limit)
    );
    for (_, ix) in hits.into_iter().take(limit) {
        let n = &graph[ix];
        out.push_str(&format!(
            "{}|{}|{}-{}|{}\n",
            n.id,
            kind_label(n.kind),
            n.start_line,
            n.end_line,
            escape(&signature(n))
        ));
    }
    out
}

fn rank(n: &Node, needle: &str) -> Option<u8> {
    let name = n.name.to_lowercase();
    if name == needle {
        Some(0)
    } else if name.starts_with(needle) {
        Some(1)
    } else if n.qualified_name.to_lowercase().contains(needle) {
        Some(2)
    } else if n.signature.to_lowercase().contains(needle) {
        Some(3)
    } else {
        None
    }
}

/// Accepts the DSL label (`fn`, `iface`) or the full kind name (`function`, `interface`).
fn kind_matches(n: &Node, kind: &str) -> bool {
    let full = match n.kind {
        NodeKind::Function => "function",
        NodeKind::Interface => "interface",
        NodeKind::Module => "module",
        other => kind_label(other),
    };
    kind.eq_ignore_ascii_case(kind_label(n.kind)) || kind.eq_ignore_ascii_case(full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture;

    #[test]
    fn map_fits_budget_and_lists_structure() {
        let g = fixture();
        let map = architecture_map(&g, &Summaries::default(), "fixture", 20, 1200);
        assert!(
            map.starts_with("# META: repo=fixture | nodes=50 |"),
            "{map}"
        );
        assert!(map.contains("# COMMUNITIES (id|size|modules|sum)\nc0|"));
        assert!(map.contains("# HUBS (name|kind|comm|loc|sig)\nhandle_request_"));
        let tight = architecture_map(&g, &Summaries::default(), "fixture", 20, 120);
        assert!(count_tokens(&tight) <= 120, "{tight}");
        assert!(tight.lines().count() < map.lines().count());
    }

    #[test]
    fn search_ranks_and_filters() {
        let g = fixture();
        let out = search_symbols(&g, "HANDLE_REQUEST_3_1", None, 5);
        let rows: Vec<&str> = out.lines().skip(2).collect();
        assert!(
            rows[0].starts_with("src/services/module_3.rs#handle_request_3_1|fn|"),
            "{out}"
        );
        assert!(out.starts_with("# SEARCH: query=HANDLE_REQUEST_3_1 | matches=1 | shown=1"));
        let files = search_symbols(&g, "module_", Some("file"), 3);
        assert!(files.contains("matches=5 | shown=3"), "{files}");
        assert!(search_symbols(&g, "module_", Some("struct"), 3).contains("matches=0"));
    }
}
