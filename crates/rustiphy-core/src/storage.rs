//! Persistent index in redb: one file holding files, nodes and the semantic
//! summary cache. Edges are not stored: loading re-resolves each file's refs,
//! which takes milliseconds and halves the file. redb locks the file, so open
//! it once per process.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use redb::{Database, Durability, ReadableTable, TableDefinition};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::extract::{FileFacts, RawRef};
use crate::graph::{CodeGraph, UpdateStats};
use crate::lang::Lang;
use crate::model::{Node, NodeKind};

/// Bump when a record layout changes; older indexes are then rebuilt.
pub const SCHEMA_VERSION: &str = "2";

const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const NODES: TableDefinition<&str, &[u8]> = TableDefinition::new("nodes");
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
    /// Re-resolved on load: cheaper to store than the edges they produce.
    unresolved_refs: Vec<RawRef>,
}

/// A node without the fields its key (`id`) and file record (`path`) already hold.
#[derive(Debug, Serialize, Deserialize)]
struct NodeData {
    kind: NodeKind,
    name: String,
    qualified_name: String,
    start_line: u32,
    end_line: u32,
    signature: String,
    hash: [u8; 32],
    community_id: u32,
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
        txn.open_table(SEMANTIC_CACHE)?;
        txn.commit()?;
        Ok(Self { db })
    }

    /// Replaces the whole index in one durable transaction.
    pub fn save_full_graph(&self, g: &CodeGraph, root: &Path) -> Result<(), CoreError> {
        let txn = self.db.begin_write()?;
        for table in [FILES, NODES] {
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
                    files.insert(path, encode(&rec)?.as_slice())?;
                }
            }
            let mut nodes = txn.open_table(NODES)?;
            for ix in g.nodes_by_id() {
                nodes.insert(g.graph()[ix].id.as_str(), node_data(g, ix)?.as_slice())?;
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
                        files.insert(path.as_str(), encode(&rec)?.as_slice())?;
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
        }
        txn.commit()?;
        Ok(())
    }

    /// A META value, such as `semantic_model`.
    pub fn meta(&self, key: &str) -> Result<Option<String>, CoreError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(META)?;
        Ok(table.get(key)?.map(|v| v.value().to_owned()))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), CoreError> {
        let txn = self.db.begin_write()?;
        txn.open_table(META)?.insert(key, value)?;
        txn.commit()?;
        Ok(())
    }

    /// Cached summaries for the given content hashes; missing keys are absent.
    pub fn semantic_get(&self, keys: &[[u8; 32]]) -> Result<HashMap<[u8; 32], String>, CoreError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SEMANTIC_CACHE)?;
        let mut out = HashMap::new();
        for key in keys {
            if let Some(v) = table.get(key)? {
                out.insert(*key, v.value().to_owned());
            }
        }
        Ok(out)
    }

    /// Stores summaries in one durable transaction: they cost GPU time to redo.
    pub fn semantic_put(&self, entries: &[([u8; 32], String)]) -> Result<(), CoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SEMANTIC_CACHE)?;
            for (key, summary) in entries {
                table.insert(key, summary.as_str())?;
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

    /// Rebuilds the in-memory graph without parsing (refs are re-resolved).
    /// `None` when no complete index of the current schema exists.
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
            let rec: FileRecord = decode(value.value())?;
            let mut file_nodes = Vec::with_capacity(rec.symbol_ids.len());
            for id in &rec.symbol_ids {
                let Some(raw) = nodes.get(id.as_str())? else {
                    return Ok(None);
                };
                let d: NodeData = decode(raw.value())?;
                communities.insert(id.clone(), d.community_id);
                file_nodes.push(Node {
                    id: id.clone(),
                    kind: d.kind,
                    name: d.name,
                    qualified_name: d.qualified_name,
                    path: path.value().to_owned(),
                    start_line: d.start_line,
                    end_line: d.end_line,
                    signature: d.signature,
                    hash: blake3::Hash::from_bytes(d.hash).to_hex().to_string(),
                });
            }
            parts.push(FileFacts {
                path: path.value().to_owned(),
                lang: rec.lang,
                nodes: file_nodes,
                contains: rec.contains,
                refs: rec.unresolved_refs,
            });
        }
        Ok(Some(CodeGraph::restore(parts, &communities)))
    }
}

fn file_record(g: &CodeGraph, path: &str) -> Option<FileRecord> {
    let state = g.files.get(path)?;
    Some(FileRecord {
        lang: state.lang,
        file_hash: hash_bytes(&g.graph()[state.nodes[0]].hash),
        symbol_ids: state
            .nodes
            .iter()
            .map(|&i| g.graph()[i].id.clone())
            .collect(),
        contains: state.contains.clone(),
        unresolved_refs: state.refs.clone(),
    })
}

fn node_data(g: &CodeGraph, ix: petgraph::stable_graph::NodeIndex) -> Result<Vec<u8>, CoreError> {
    let n = &g.graph()[ix];
    encode(&NodeData {
        kind: n.kind,
        name: n.name.clone(),
        qualified_name: n.qualified_name.clone(),
        start_line: n.start_line,
        end_line: n.end_line,
        signature: n.signature.clone(),
        hash: hash_bytes(&n.hash),
        community_id: g.communities().get(&ix).copied().unwrap_or_default(),
    })
}

fn hash_bytes(hex: &str) -> [u8; 32] {
    blake3::Hash::from_hex(hex)
        .map(|h| *h.as_bytes())
        .unwrap_or_default()
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, CoreError> {
    bincode::serde::encode_to_vec(value, bincode::config::standard())
        .map_err(|e| CoreError::Encode(Box::new(e)))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CoreError> {
    bincode::serde::decode_from_slice(bytes, bincode::config::standard())
        .map(|(value, _)| value)
        .map_err(|e| CoreError::Decode(Box::new(e)))
}

#[cfg(test)]
mod tests {
    use petgraph::visit::{EdgeRef, IntoEdgeReferences};

    use crate::graph::EdgeId;

    use super::*;

    fn dump(g: &CodeGraph) -> (Vec<Node>, Vec<EdgeId>, Vec<(String, u32)>) {
        let mut nodes: Vec<Node> = g.graph().node_weights().cloned().collect();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        let mut edges: Vec<EdgeId> = g
            .graph()
            .edge_references()
            .map(|e| g.edge_id((e.source(), e.target(), *e.weight())))
            .collect();
        edges.sort();
        let mut comms: Vec<(String, u32)> = g
            .communities()
            .iter()
            .map(|(ix, c)| (g.graph()[*ix].id.clone(), *c))
            .collect();
        comms.sort();
        (nodes, edges, comms)
    }

    #[test]
    fn test_bincode_redb_migration() {
        let dir = tempfile::tempdir().unwrap();
        let facts = [
            crate::extract::extract("a.rs", Lang::Rust, "pub fn a() { b(); }\npub fn b() {}"),
            crate::extract::extract(
                "c.py",
                Lang::Python,
                "class C:\n    def m(self):\n        pass\n",
            ),
        ]
        .map(Option::unwrap);
        let g = CodeGraph::build(&facts);
        let store = GraphStore::open_or_create(&dir.path().join("index.redb")).unwrap();
        store.save_full_graph(&g, dir.path()).unwrap();
        let loaded = store.load_graph().unwrap().expect("current schema loads");
        assert_eq!(dump(&loaded), dump(&g));

        let txn = store.db.begin_write().unwrap();
        txn.open_table(META)
            .unwrap()
            .insert("schema_version", "1")
            .unwrap();
        txn.commit().unwrap();
        assert!(store.load_graph().unwrap().is_none());
    }
}
