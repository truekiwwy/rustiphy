//! Summaries for nodes and communities, keyed by model and content hash so
//! that only changed code, or a new model, ever reaches the server.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use petgraph::stable_graph::NodeIndex;
use rustiphy_compact::dsl::{self, Summaries};
use rustiphy_core::scan::read_source;
use rustiphy_core::{CodeGraph, GraphStore, Node, NodeKind, reconcile};
use tokio::task::JoinSet;

use crate::client::{LlmClient, LlmConfig};
use crate::error::LlmError;

pub const NODE_PROMPT: &str = "You describe code symbols for a code map. Answer with one technical sentence of at most 12 words saying what the symbol does. No markdown, no quotes, no preamble.";
pub const COMMUNITY_PROMPT: &str = "You name groups of related code symbols. Answer with a label of 3 to 6 words naming their shared functional domain. No markdown, no quotes, no preamble.";

const MAX_SUMMARY_CHARS: usize = 120;
/// Shorter definitions are their own summary.
const MIN_LINES: u32 = 3;
const MAX_SNIPPET_CHARS: usize = 4000;
const MAX_COMMUNITY_MEMBERS: usize = 40;
const MIN_COMMUNITY_MEMBERS: usize = 3;
/// Results are written to the cache in batches of this size.
const BATCH: usize = 32;
/// Prompts are built and run this many at a time, so memory follows the chunk
/// size rather than the repository size.
const PROMPT_CHUNK: usize = 256;
/// META key naming the model whose summaries `cached_summaries` returns.
pub const MODEL_META_KEY: &str = "semantic_model";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnrichStats {
    /// No LLM server answered: nothing was attempted.
    pub offline: bool,
    pub skipped: usize,
    pub cached: usize,
    pub summarized: usize,
    pub failed: usize,
    pub communities_cached: usize,
    pub communities_summarized: usize,
}

/// Summarizes every non-trivial node and community whose key is not cached
/// yet. The graph is first reconciled with the disk, so the code sent in a
/// prompt is exactly the code its hash describes. Returns `offline` instead of
/// an error when no server is reachable.
pub async fn enrich(
    g: &mut CodeGraph,
    root: &Path,
    store: &GraphStore,
    cfg: &LlmConfig,
) -> Result<EnrichStats, LlmError> {
    let mut st = EnrichStats::default();
    let Some(client) = LlmClient::connect(cfg).await? else {
        st.offline = true;
        return Ok(st);
    };
    reconcile(g, Some(store), root)?;
    let model = client.model().to_owned();
    store.set_meta(MODEL_META_KEY, &model)?;
    let g: &CodeGraph = g;
    let graph = g.graph();

    // Identical definitions share a hash, so they share one request.
    let mut nodes: BTreeMap<[u8; 32], NodeIndex> = BTreeMap::new();
    for ix in g.nodes_by_id() {
        match node_key(&model, &graph[ix]).filter(|_| worth_summarizing(&graph[ix])) {
            Some(k) => {
                nodes.entry(k).or_insert(ix);
            }
            None => st.skipped += 1,
        }
    }
    let keys: Vec<[u8; 32]> = nodes.keys().copied().collect();
    let cached = store.semantic_get(&keys)?;
    st.cached = cached.len();
    let pending: Vec<([u8; 32], NodeIndex)> = nodes
        .iter()
        .filter(|(k, _)| !cached.contains_key(*k))
        .map(|(k, ix)| (*k, *ix))
        .collect();
    let mut sources: HashMap<String, Option<String>> = HashMap::new();
    for chunk in pending.chunks(PROMPT_CHUNK) {
        let mut jobs = Vec::with_capacity(chunk.len());
        for (k, ix) in chunk {
            match node_prompt(&graph[*ix], root, &mut sources) {
                Some(prompt) => jobs.push((*k, prompt)),
                None => st.failed += 1,
            }
        }
        let (ok, failed) = run(&client, NODE_PROMPT, jobs, 48, store).await?;
        st.summarized += ok;
        st.failed += failed;
    }

    let labels = dsl::community_labels(g);
    let communities = community_keys(&model, g);
    let keys: Vec<[u8; 32]> = communities.values().map(|(k, _)| *k).collect();
    let cached = store.semantic_get(&keys)?;
    st.communities_cached = cached.len();
    let pending: Vec<u32> = communities
        .iter()
        .filter(|(_, (k, members))| {
            !cached.contains_key(k) && members.len() >= MIN_COMMUNITY_MEMBERS
        })
        .map(|(c, _)| *c)
        .collect();
    for chunk in pending.chunks(PROMPT_CHUNK) {
        let jobs: Vec<([u8; 32], String)> = chunk
            .iter()
            .map(|c| {
                let (k, members) = &communities[c];
                (*k, community_prompt(g, labels.get(c), members))
            })
            .collect();
        let (ok, failed) = run(&client, COMMUNITY_PROMPT, jobs, 16, store).await?;
        st.communities_summarized += ok;
        st.failed += failed;
    }
    Ok(st)
}

/// Summaries cached for this graph by the last model used. Never touches the network.
pub fn cached_summaries(g: &CodeGraph, store: &GraphStore) -> Result<Summaries, LlmError> {
    let Some(model) = store.meta(MODEL_META_KEY)? else {
        return Ok(Summaries::default());
    };
    let graph = g.graph();
    let node_keys: Vec<(NodeIndex, [u8; 32])> = g
        .nodes_by_id()
        .filter_map(|ix| Some((ix, node_key(&model, &graph[ix])?)))
        .collect();
    let keys: Vec<[u8; 32]> = node_keys.iter().map(|(_, k)| *k).collect();
    let found = store.semantic_get(&keys)?;
    let nodes = node_keys
        .into_iter()
        .filter_map(|(ix, k)| Some((graph[ix].id.clone(), found.get(&k)?.clone())))
        .collect();
    let communities = community_keys(&model, g);
    let keys: Vec<[u8; 32]> = communities.values().map(|(k, _)| *k).collect();
    let found = store.semantic_get(&keys)?;
    let communities = communities
        .into_iter()
        .filter_map(|(c, (k, _))| Some((c, found.get(&k)?.clone())))
        .collect();
    Ok(Summaries { nodes, communities })
}

/// Cache key of a community: the model plus its members' ids and hashes, in id
/// order. Prefixed so it can never collide with a node key.
pub fn community_keys(model: &str, g: &CodeGraph) -> BTreeMap<u32, ([u8; 32], Vec<NodeIndex>)> {
    let graph = g.graph();
    let mut members: BTreeMap<u32, Vec<NodeIndex>> = BTreeMap::new();
    for ix in g.nodes_by_id() {
        if let Some(&c) = g.communities().get(&ix) {
            members.entry(c).or_default().push(ix);
        }
    }
    members
        .into_iter()
        .map(|(c, ixs)| {
            let mut h = blake3::Hasher::new();
            h.update(b"rustiphy-community\0");
            h.update(model.as_bytes());
            h.update(b"\0");
            for &ix in &ixs {
                h.update(graph[ix].id.as_bytes());
                h.update(b"\0");
                h.update(graph[ix].hash.as_bytes());
                h.update(b"\n");
            }
            let symbols = ixs
                .into_iter()
                .filter(|&ix| graph[ix].kind != NodeKind::File)
                .collect();
            (c, (*h.finalize().as_bytes(), symbols))
        })
        .collect()
}

/// `blake3(model \0 definition hash)`: equivalent to hashing the definition
/// bytes, since the definition hash already identifies them.
fn node_key(model: &str, n: &Node) -> Option<[u8; 32]> {
    let definition = blake3::Hash::from_hex(&n.hash).ok()?;
    let mut h = blake3::Hasher::new();
    h.update(model.as_bytes());
    h.update(b"\0");
    h.update(definition.as_bytes());
    Some(*h.finalize().as_bytes())
}

fn worth_summarizing(n: &Node) -> bool {
    !matches!(n.kind, NodeKind::File | NodeKind::Module)
        && n.end_line.saturating_sub(n.start_line) + 1 >= MIN_LINES
}

fn node_prompt(
    n: &Node,
    root: &Path,
    sources: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let src = sources
        .entry(n.path.clone())
        .or_insert_with(|| read_source(&root.join(&n.path)).ok())
        .as_deref()?;
    let first = n.start_line.saturating_sub(1) as usize;
    let len = (n.end_line + 1).saturating_sub(n.start_line) as usize;
    let code: String = src
        .lines()
        .skip(first)
        .take(len)
        .collect::<Vec<_>>()
        .join("\n");
    let code = truncate(&code, MAX_SNIPPET_CHARS);
    Some(format!(
        "{:?} {} in {}:\n{code}",
        n.kind, n.qualified_name, n.path
    ))
}

fn community_prompt(g: &CodeGraph, label: Option<&String>, members: &[NodeIndex]) -> String {
    let graph = g.graph();
    let list: Vec<String> = members
        .iter()
        .take(MAX_COMMUNITY_MEMBERS)
        .map(|&ix| {
            format!(
                "- {} {}",
                dsl::kind_label(graph[ix].kind),
                graph[ix].qualified_name
            )
        })
        .collect();
    format!(
        "Modules: {}\nSymbols:\n{}",
        label.map_or("", String::as_str),
        list.join("\n")
    )
}

async fn run(
    client: &LlmClient,
    system: &'static str,
    jobs: Vec<([u8; 32], String)>,
    max_tokens: u32,
    store: &GraphStore,
) -> Result<(usize, usize), LlmError> {
    let mut set = JoinSet::new();
    for (k, prompt) in jobs {
        let client = client.clone();
        set.spawn(async move { (k, client.complete(system, &prompt, max_tokens).await) });
    }
    let (mut ok, mut failed) = (0, 0);
    let mut batch = Vec::with_capacity(BATCH);
    while let Some(joined) = set.join_next().await {
        match joined.ok().and_then(|(k, r)| Some((k, clean(&r.ok()?)?))) {
            Some(entry) => {
                batch.push(entry);
                ok += 1;
            }
            None => failed += 1,
        }
        if batch.len() >= BATCH {
            store.semantic_put(&batch)?;
            batch.clear();
        }
    }
    store.semantic_put(&batch)?;
    Ok((ok, failed))
}

/// One line, no wrapping quotes or markup, at most 120 characters.
pub fn clean(answer: &str) -> Option<String> {
    let line = answer.split_whitespace().collect::<Vec<_>>().join(" ");
    let line =
        line.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*') || c.is_whitespace());
    (!line.is_empty()).then(|| truncate(line, MAX_SUMMARY_CHARS))
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => text[..cut].trim_end().to_owned(),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_flattens_and_bounds_answers() {
        assert_eq!(
            clean("  \"Parses JWT\n tokens.\"  ").as_deref(),
            Some("Parses JWT tokens.")
        );
        assert_eq!(clean("``` ```"), None);
        let long = "word ".repeat(60);
        assert!(clean(&long).unwrap().chars().count() <= MAX_SUMMARY_CHARS);
    }
}
