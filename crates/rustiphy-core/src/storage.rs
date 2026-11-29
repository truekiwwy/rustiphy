//! Persistent index in redb: one file holding files, nodes, edges and the
//! semantic summary cache. redb locks the file, so open it once per process.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use redb::{Database, Durability, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::extract::{FileFacts, RawRef};
use crate::graph::{CodeGraph, EdgeId, UpdateStats};
use crate::lang::Lang;
use crate::model::{EdgeKind, Node};

/// Bump when a record layout changes; older indexes are then rebuilt.
pub const SCHEMA_VERSION: &str = "1";

const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const NODES: TableDefinition<&str, &[u8]> = TableDefinition::new("nodes");
const EDGES: TableDefinition<&str, &[u8]> = TableDefinition::new("edges");
/// blake3 of a symbol or community -> one-sentence summary. A summary stays
/// valid as long as the content hash it is keyed by does.
pub const SEMANTIC_CACHE: TableDefinition<&[u8; 32], &str> = TableDefinition::new("semantic_cache");

#[derive(Debug, Serialize, Deserialize)]
struct FileRecord {
    lang: Lang,
    file_hash: [u8; 32],
    /// File node first, then symbols in extraction order.
    symbol_ids: Vec<String>,
    contains: Vec<(usize, usize)>,
    unresolved_refs: Vec<RawRef>,
    /// Edges resolved from this file; restoring them skips resolution on load.
    edges: Vec<EdgeId>,
}

#[derive(Debug, Serialize, Deserialize)]
struct NodeData {
    #[serde(flatten)]
    node: Node,
    community_id: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct EdgeData {
    source: String,
    kind: EdgeKind,
    target: String,
}

pub struct GraphStore {
    db: Database,
}

impl GraphStore {
    /// `<root>/.rustiphy/index.redb`.
    pub fn default_path(root: &Path) -> PathBuf {
        root.join(".rustiphy").join("index.redb")
    }

    pub fn open_or_create(db_path: &Path) -> Result<Self, CoreError> {
        if let Some(dir) = db_path.parent() {
            fs::create_dir_all(dir).map_err(|source| CoreError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
        }
        let db = Database::create(db_path)?;
        let txn = db.begin_write()?;
        txn.open_table(META)?;
        txn.open_table(FILES)?;
        txn.open_table(NODES)?;
        txn.open_table(EDGES)?;
        txn.open_table(SEMANTIC_CACHE)?;
        txn.commit()?;
        Ok(Self { db })
    }

    /// Replaces the whole index in one durable transaction.
    pub fn save_full_graph(&self, g: &CodeGraph, root: &Path) -> Result<(), CoreError> {
        let txn = self.db.begin_write()?;
        for table in [FILES, NODES, EDGES] {
            txn.delete_table(table)?;
        }
        {
            let mut meta = txn.open_table(META)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
                .to_string();
            meta.insert("schema_version", SCHEMA_VERSION)?;
            meta.insert("root", root.to_string_lossy().as_ref())?;
            meta.insert("last_build", now.as_str())?;

            let mut files = txn.open_table(FILES)?;
            for path in g.files() {
                if let Some(rec) = file_record(g, path) {
                    files.insert(path, serde_json::to_vec(&rec)?.as_slice())?;
                }
            }
            let mut nodes = txn.open_table(NODES)?;
            for ix in g.graph().node_indices() {
                nodes.insert(g.graph()[ix].id.as_str(), node_data(g, ix)?.as_slice())?;
            }
            let mut edges = txn.open_table(EDGES)?;
            for e in g.graph().edge_references() {
                let id = g.edge_id((e.source(), e.target(), *e.weight()));
                edges.insert(edge_key(&id).as_str(), edge_data(id)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Persists only what an incremental update touched.
    pub fn apply(&self, g: &CodeGraph, st: &UpdateStats) -> Result<(), CoreError> {
        if st.is_unchanged() {
            return Ok(());
        }
        let mut txn = self.db.begin_write()?;
        // Skips fsync: a lost commit is harmless since startup re-hashes every file.
        txn.set_durability(Durability::Eventual);
        {
            let mut files = txn.open_table(FILES)?;
            for path in &st.delta.files {
                match file_record(g, path) {
                    Some(rec) => {
                        files.insert(path.as_str(), serde_json::to_vec(&rec)?.as_slice())?;
                    }
                    None => {
                        files.remove(path.as_str())?;
                    }
                }
            }
            let mut nodes = txn.open_table(NODES)?;
            for id in &st.delta.removed_nodes {
                nodes.remove(id.as_str())?;
            }
            for id in &st.delta.nodes {
                if let Some(ix) = g.index_of(id) {
                    nodes.insert(id.as_str(), node_data(g, ix)?.as_slice())?;
                }
            }
            let mut edges = txn.open_table(EDGES)?;
            for id in &st.delta.removed_edges {
                edges.remove(edge_key(id).as_str())?;
            }
            for id in &st.delta.added_edges {
                edges.insert(edge_key(id).as_str(), edge_data(id.clone())?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Makes every previous commit durable.
    pub fn flush(&self) -> Result<(), CoreError> {
        let mut txn = self.db.begin_write()?;
        txn.set_durability(Durability::Immediate);
        txn.commit()?;
        Ok(())
    }

    /// Rebuilds the in-memory graph without parsing. `None` when no complete
    /// index of the current schema exists.
    pub fn load_graph(&self) -> Result<Option<CodeGraph>, CoreError> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        if meta
            .get("schema_version")?
            .is_none_or(|v| v.value() != SCHEMA_VERSION)
        {
            return Ok(None);
        }
        let files = txn.open_table(FILES)?;
        let nodes = txn.open_table(NODES)?;
        let mut parts = Vec::new();
        let mut communities = HashMap::new();
        for entry in files.iter()? {
            let (path, value) = entry?;
            let rec: FileRecord = serde_json::from_slice(value.value())?;
            let mut file_nodes = Vec::with_capacity(rec.symbol_ids.len());
            for id in &rec.symbol_ids {
                let Some(raw) = nodes.get(id.as_str())? else {
                    return Ok(None);
                };
                let data: NodeData = serde_json::from_slice(raw.value())?;
                communities.insert(id.clone(), data.community_id);
                file_nodes.push(data.node);
            }
            parts.push((
                FileFacts {
                    path: path.value().to_owned(),
                    lang: rec.lang,
                    nodes: file_nodes,
                    contains: rec.contains,
                    refs: rec.unresolved_refs,
                },
                rec.edges,
            ));
        }
        Ok(Some(CodeGraph::restore(parts, &communities)))
    }
}

fn file_record(g: &CodeGraph, path: &str) -> Option<FileRecord> {
    let state = g.files.get(path)?;
    let file_node = &g.graph()[state.nodes[0]];
    Some(FileRecord {
        lang: state.lang,
        file_hash: blake3::Hash::from_hex(&file_node.hash)
            .map(|h| *h.as_bytes())
            .unwrap_or_default(),
        symbol_ids: state
            .nodes
            .iter()
            .map(|&i| g.graph()[i].id.clone())
            .collect(),
        contains: state.contains.clone(),
        unresolved_refs: state.refs.clone(),
        edges: state.produced.iter().map(|&e| g.edge_id(e)).collect(),
    })
}

fn node_data(g: &CodeGraph, ix: petgraph::stable_graph::NodeIndex) -> Result<Vec<u8>, CoreError> {
    let data = NodeData {
        node: g.graph()[ix].clone(),
        community_id: g.communities().get(&ix).copied().unwrap_or_default(),
    };
    Ok(serde_json::to_vec(&data)?)
}

fn edge_key((source, kind, target): &EdgeId) -> String {
    format!("{source}|{}|{target}", kind.as_str())
}

fn edge_data((source, kind, target): EdgeId) -> Result<Vec<u8>, CoreError> {
    Ok(serde_json::to_vec(&EdgeData {
        source,
        kind,
        target,
    })?)
}
