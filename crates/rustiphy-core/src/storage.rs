//! Persistent index in redb: one file holding files, nodes and the semantic
//! summary cache. Edges are not stored: loading re-resolves each file's refs,
//! which takes milliseconds and halves the file. The first process to open the
//! file writes to it; the others read it and follow its commits.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use redb::{
    Builder, CompactionMode, ConcurrencyMode, Database, DatabaseError, ReadOnlyDatabase,
    ReadTransaction, ReadableDatabase, ReadableTable, StorageError, TableDefinition, TableError,
    WriteTransaction,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::extract::{FieldType, FileFacts, RawRef};
use crate::graph::{CodeGraph, UpdateStats};
use crate::imports::Export;
use crate::lang::{Engine, Lang, LanguageRegistry};
use crate::model::{Node, NodeKind};
use crate::scan::{Skipped, Stamp};

/// Bump when a record layout or the resolution rules change; older indexes are then rebuilt.
pub const SCHEMA_VERSION: &str = "13";

pub(crate) const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const NODES: TableDefinition<&str, &[u8]> = TableDefinition::new("nodes");
/// Files left out of the index, so they are not read again.
const SKIPPED: TableDefinition<&str, &[u8]> = TableDefinition::new("skipped");
/// blake3 of a symbol or community -> one-sentence summary. A summary stays
/// valid as long as the content hash it is keyed by does.
pub const SEMANTIC_CACHE: TableDefinition<&[u8; 32], &str> = TableDefinition::new("semantic_cache");

/// How long to wait for a process that is creating or closing the index.
const OPEN_TIMEOUT: Duration = Duration::from_millis(500);
const OPEN_RETRY: Duration = Duration::from_millis(20);

#[derive(Debug, Serialize, Deserialize)]
struct FileRecord {
    lang: Lang,
    /// Where the symbols come from: a syntax tree, `rustiphy.toml` or built-in patterns.
    engine: Engine,
    file_hash: [u8; 32],
    /// File node first, then symbols in extraction order.
    symbol_ids: Vec<String>,
    contains: Vec<(usize, usize)>,
    /// Re-resolved on load: cheaper to store than the edges they produce.
    unresolved_refs: Vec<RawRef>,
    exports: Vec<Export>,
    fields: BTreeMap<String, BTreeMap<String, FieldType>>,
    aliases: BTreeMap<String, FieldType>,
    stamp: Option<Stamp>,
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

enum Handle {
    Writer(Database),
    Reader(ReadOnlyDatabase),
}

pub struct GraphStore {
    db: Handle,
}

impl GraphStore {
    /// `<root>/.rustiphy/index.redb`.
    pub fn default_path(root: &Path) -> PathBuf {
        root.join(".rustiphy").join("index.redb")
    }

    /// Opens the index for writing, or read-only when another process writes to it.
    pub fn open_or_create(db_path: &Path) -> Result<Self, CoreError> {
        refuse_links(db_path)?;
        let deadline = Instant::now() + OPEN_TIMEOUT;
        loop {
            match Self::open_writer(db_path) {
                Err(CoreError::Store(e)) if matches!(*e, redb::Error::DatabaseAlreadyOpen) => {}
                opened => return opened,
            }
            match Self::open_reader(db_path) {
                Ok(store) => return Ok(store),
                // The writer may still be creating or closing the file.
                Err(_) if Instant::now() < deadline => thread::sleep(OPEN_RETRY),
                Err(e) => return Err(e),
            }
        }
    }

    /// Opens an existing index without creating, repairing or locking anything.
    pub fn open_read_only(db_path: &Path) -> Result<Self, CoreError> {
        refuse_links(db_path)?;
        Self::open_reader(db_path)
    }

    fn open_reader(db_path: &Path) -> Result<Self, CoreError> {
        let db = builder().open_read_only(db_path)?;
        let txn = db.begin_read()?;
        txn.open_table(META)?;
        Ok(Self {
            db: Handle::Reader(db),
        })
    }

    fn open_writer(db_path: &Path) -> Result<Self, CoreError> {
        if let Some(dir) = db_path.parent() {
            fs::create_dir_all(dir).map_err(|source| CoreError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
        }
        let db = match builder().create(db_path) {
            Ok(db) => db,
            // The index is a cache: an unreadable or older-format file is set aside and rebuilt.
            Err(DatabaseError::Storage(StorageError::Io(e)))
                if e.kind() == std::io::ErrorKind::InvalidData =>
            {
                recreate(db_path)?
            }
            Err(
                DatabaseError::Storage(StorageError::Corrupted(_))
                | DatabaseError::UpgradeRequired(_),
            ) => recreate(db_path)?,
            Err(e) => return Err(e.into()),
        };
        // Every commit waits for the disk, so an existing index is opened without one.
        let created = match db.begin_read()?.open_table(META) {
            Ok(_) => false,
            Err(TableError::TableDoesNotExist(_)) => true,
            Err(e) => return Err(e.into()),
        };
        if created {
            let txn = db.begin_write()?;
            txn.open_table(META)?;
            txn.open_table(FILES)?;
            txn.open_table(NODES)?;
            txn.open_table(SKIPPED)?;
            txn.open_table(SEMANTIC_CACHE)?;
            txn.commit()?;
        }
        Ok(Self {
            db: Handle::Writer(db),
        })
    }

    /// False when another process owns the index: this handle only reads it.
    pub fn is_writable(&self) -> bool {
        matches!(self.db, Handle::Writer(_))
    }

    pub(crate) fn read(&self) -> Result<ReadTransaction, CoreError> {
        Ok(match &self.db {
            Handle::Writer(db) => db.begin_read()?,
            Handle::Reader(db) => db.begin_read()?,
        })
    }

    pub(crate) fn write(&self) -> Result<WriteTransaction, CoreError> {
        match &self.db {
            Handle::Writer(db) => Ok(db.begin_write()?),
            Handle::Reader(_) => Err(CoreError::ReadOnly),
        }
    }

    /// Replaces the whole index in one durable transaction, then compacts the
    /// file: rewriting every table copies live pages, which would otherwise
    /// leave the file near twice its live size.
    pub fn save_full_graph(&mut self, g: &CodeGraph, root: &Path) -> Result<(), CoreError> {
        self.replace(g, root)?;
        self.compact()?;
        Ok(())
    }

    /// [`Self::save_full_graph`] without compacting.
    pub(crate) fn replace(&self, g: &CodeGraph, root: &Path) -> Result<(), CoreError> {
        let txn = self.write()?;
        for table in [FILES, NODES, SKIPPED] {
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
            meta.insert("languages", g.extracted_with.as_str())?;

            let mut skipped = txn.open_table(SKIPPED)?;
            for (path, skip) in &g.skipped {
                skipped.insert(path.as_str(), encode(skip)?.as_slice())?;
            }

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

    /// Shrinks the file by reclaiming free pages. No-op for a read-only handle.
    pub fn compact(&mut self) -> Result<bool, CoreError> {
        match &mut self.db {
            Handle::Writer(db) => Ok(db.compact(CompactionMode::Balanced)?),
            Handle::Reader(_) => Ok(false),
        }
    }

    /// Persists only what an incremental update touched.
    pub fn apply(&self, g: &CodeGraph, st: &UpdateStats) -> Result<(), CoreError> {
        if st.is_unchanged() {
            return Ok(());
        }
        let txn = self.write()?;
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
            let mut skipped = txn.open_table(SKIPPED)?;
            for path in &st.delta.skipped {
                match g.skipped.get(path) {
                    Some(skip) => {
                        skipped.insert(path.as_str(), encode(skip)?.as_slice())?;
                    }
                    None => {
                        skipped.remove(path.as_str())?;
                    }
                }
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Schema of an index written by another version of rustiphy, which is
    /// about to be rebuilt; `None` when it is current or empty.
    pub fn outdated_schema(&self) -> Result<Option<String>, CoreError> {
        Ok(self.meta("schema_version")?.filter(|v| v != SCHEMA_VERSION))
    }

    /// A META value, such as `semantic_model`.
    pub fn meta(&self, key: &str) -> Result<Option<String>, CoreError> {
        let txn = self.read()?;
        let table = txn.open_table(META)?;
        Ok(table.get(key)?.map(|v| v.value().to_owned()))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), CoreError> {
        let txn = self.write()?;
        txn.open_table(META)?.insert(key, value)?;
        txn.commit()?;
        Ok(())
    }

    /// Cached summaries for the given content hashes; missing keys are absent.
    pub fn semantic_get(&self, keys: &[[u8; 32]]) -> Result<HashMap<[u8; 32], String>, CoreError> {
        let txn = self.read()?;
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
        let txn = self.write()?;
        {
            let mut table = txn.open_table(SEMANTIC_CACHE)?;
            for (key, summary) in entries {
                table.insert(key, summary.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Whether the stored index describes exactly the files on disk, with the
    /// same stamps, so a rebuild would change nothing. `None` when no complete
    /// index of the current schema exists.
    pub fn matches_disk(&self, root: &Path) -> Result<Option<bool>, CoreError> {
        let txn = self.read()?;
        let meta = txn.open_table(META)?;
        if meta
            .get("schema_version")?
            .is_none_or(|v| v.value() != SCHEMA_VERSION)
        {
            return Ok(None);
        }
        let mut raw_files = Vec::new();
        for entry in txn.open_table(FILES)?.iter()? {
            let (path, value) = entry?;
            raw_files.push((path.value().to_owned(), value.value().to_vec()));
        }
        let Some(stored) = raw_files
            .into_par_iter()
            .map(|(path, raw)| decode::<FileRecord>(&raw).ok().map(|r| (path, r.stamp)))
            .collect::<Option<HashMap<String, Option<Stamp>>>>()
        else {
            return Ok(None);
        };
        let registry = LanguageRegistry::load(root)?;
        if meta
            .get("languages")?
            .is_none_or(|v| v.value() != registry.fingerprint())
        {
            return Ok(Some(false));
        }
        let Some(skipped) = read_skipped(&txn)? else {
            return Ok(None);
        };
        let (files, _) = crate::scan::source_files(root, &registry)?;
        // Files the build skipped are legitimately absent from the index;
        // anything else on disk that the index lacks is a change.
        let (accounted, all_ok) = files
            .par_iter()
            .map(|f| {
                let same = |stamp: Option<Stamp>| {
                    stamp.is_some()
                        && fs::metadata(&f.abs).ok().as_ref().and_then(Stamp::of) == stamp
                };
                match (stored.get(&f.rel), skipped.get(&f.rel)) {
                    (Some(stamp), _) => (1usize, same(*stamp)),
                    (None, Some(skip)) => (0, same(skip.stamp)),
                    (None, None) => (0, false),
                }
            })
            .fold(|| (0usize, true), |(n, ok), (p, k)| (n + p, ok && k))
            .reduce(|| (0usize, true), |(n1, o1), (n2, o2)| (n1 + n2, o1 && o2));
        Ok(Some(all_ok && accounted == stored.len()))
    }

    /// Rebuilds the in-memory graph without parsing (refs are re-resolved).
    /// `None` when no complete index of the current schema exists.
    pub fn load_graph(&self) -> Result<Option<CodeGraph>, CoreError> {
        let txn = self.read()?;
        let meta = txn.open_table(META)?;
        if meta
            .get("schema_version")?
            .is_none_or(|v| v.value() != SCHEMA_VERSION)
        {
            return Ok(None);
        }
        let languages = meta.get("languages")?.map(|v| v.value().to_owned());
        let Some(skipped) = read_skipped(&txn)? else {
            return Ok(None);
        };
        // Raw bytes are copied out first so the bincode decoding can run on all cores.
        let mut raw_files = Vec::new();
        for entry in txn.open_table(FILES)?.iter()? {
            let (path, value) = entry?;
            raw_files.push((path.value().to_owned(), value.value().to_vec()));
        }
        let mut raw_nodes = Vec::new();
        for entry in txn.open_table(NODES)?.iter()? {
            let (id, value) = entry?;
            raw_nodes.push((id.value().to_owned(), value.value().to_vec()));
        }
        // A record that no longer decodes means the index is unusable, not that the run failed.
        let Some(node_data) = raw_nodes
            .into_par_iter()
            .map(|(id, raw)| decode::<NodeData>(&raw).ok().map(|d| (id, d)))
            .collect::<Option<HashMap<String, NodeData>>>()
        else {
            return Ok(None);
        };
        let Some(records) = raw_files
            .into_par_iter()
            .map(|(path, raw)| decode::<FileRecord>(&raw).ok().map(|r| (path, r)))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let communities: HashMap<String, u32> = node_data
            .par_iter()
            .map(|(id, d)| (id.clone(), d.community_id))
            .collect();
        let Some(parts): Option<Vec<FileFacts>> = records
            .into_par_iter()
            .map(|(path, rec)| {
                let mut file_nodes = Vec::with_capacity(rec.symbol_ids.len());
                for id in &rec.symbol_ids {
                    let d = node_data.get(id)?;
                    file_nodes.push(Node {
                        id: id.clone(),
                        kind: d.kind,
                        name: d.name.clone(),
                        qualified_name: d.qualified_name.clone(),
                        path: path.clone(),
                        start_line: d.start_line,
                        end_line: d.end_line,
                        signature: d.signature.clone(),
                        hash: blake3::Hash::from_bytes(d.hash).to_hex().to_string(),
                    });
                }
                Some(FileFacts {
                    path,
                    lang: rec.lang,
                    engine: rec.engine,
                    nodes: file_nodes,
                    contains: rec.contains,
                    refs: rec.unresolved_refs,
                    exports: rec.exports,
                    fields: rec.fields,
                    aliases: rec.aliases,
                    stamp: rec.stamp,
                })
            })
            .collect()
        else {
            return Ok(None);
        };
        // Freed before resolution, which is where loading peaks.
        drop(node_data);
        let mut g = CodeGraph::restore(parts, &communities);
        g.extracted_with = languages.unwrap_or_default();
        g.skipped = skipped;
        Ok(Some(g))
    }
}

/// `None` when a record no longer decodes.
fn read_skipped(txn: &ReadTransaction) -> Result<Option<BTreeMap<String, Skipped>>, CoreError> {
    let mut out = BTreeMap::new();
    for entry in txn.open_table(SKIPPED)?.iter()? {
        let (path, value) = entry?;
        let Ok(skip) = decode(value.value()) else {
            return Ok(None);
        };
        out.insert(path.value().to_owned(), skip);
    }
    Ok(Some(out))
}

fn builder() -> Builder {
    let mut builder = Builder::new();
    builder.set_concurrency_mode(ConcurrencyMode::SingleWriter);
    builder
}

/// Moves an unusable index to `index.redb.old` and starts a new one.
/// A clone may bring the folder of an index as a link: opening it would then
/// write wherever the link points.
fn refuse_links(db_path: &Path) -> Result<(), CoreError> {
    let link = [db_path.parent(), Some(db_path)]
        .into_iter()
        .flatten()
        .find(|path| path.is_symlink());
    match link {
        None => Ok(()),
        Some(path) => Err(CoreError::Config {
            path: path.to_path_buf(),
            reason: "is a symbolic link, which rustiphy does not write through: remove it"
                .to_owned(),
        }),
    }
}

fn recreate(db_path: &Path) -> Result<Database, CoreError> {
    let stale = db_path.with_extension("redb.old");
    fs::rename(db_path, &stale).map_err(|source| CoreError::Io {
        path: stale,
        source,
    })?;
    Ok(builder().create(db_path)?)
}

fn file_record(g: &CodeGraph, path: &str) -> Option<FileRecord> {
    let state = g.files.get(path)?;
    Some(FileRecord {
        lang: state.lang,
        engine: state.engine,
        file_hash: hash_bytes(&g.graph()[state.nodes[0]].hash),
        symbol_ids: state
            .nodes
            .iter()
            .map(|&i| g.graph()[i].id.clone())
            .collect(),
        contains: state.contains.clone(),
        unresolved_refs: state.refs.clone(),
        exports: state.exports.clone(),
        fields: state.fields.clone(),
        aliases: state.aliases.clone(),
        stamp: state.stamp,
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

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, CoreError> {
    bincode::serde::encode_to_vec(value, bincode::config::standard())
        .map_err(|e| CoreError::Encode(Box::new(e)))
}

pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CoreError> {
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
            crate::extract::extract("a.rs", Lang::RUST, "pub fn a() { b(); }\npub fn b() {}"),
            crate::extract::extract(
                "c.py",
                Lang::PYTHON,
                "class C:\n    def m(self):\n        pass\n",
            ),
        ]
        .map(Option::unwrap);
        let g = CodeGraph::build(&facts);
        let mut store = GraphStore::open_or_create(&dir.path().join("index.redb")).unwrap();
        store.save_full_graph(&g, dir.path()).unwrap();
        let loaded = store.load_graph().unwrap().expect("current schema loads");
        assert_eq!(dump(&loaded), dump(&g));
        assert_eq!(store.outdated_schema().unwrap(), None);

        let txn = store.write().unwrap();
        txn.open_table(META)
            .unwrap()
            .insert("schema_version", "8")
            .unwrap();
        txn.commit().unwrap();
        assert!(store.load_graph().unwrap().is_none());
        assert_eq!(store.outdated_schema().unwrap().as_deref(), Some("8"));
        assert_eq!(store.matches_disk(dir.path()).unwrap(), None);
    }

    #[test]
    fn test_undecodable_record_means_no_index() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::extract::extract("a.rs", Lang::RUST, "pub fn a() {}").unwrap();
        let g = CodeGraph::build(&[facts]);
        let mut store = GraphStore::open_or_create(&dir.path().join("index.redb")).unwrap();
        store.save_full_graph(&g, dir.path()).unwrap();
        let txn = store.write().unwrap();
        txn.open_table(FILES)
            .unwrap()
            .insert("a.rs", [0xffu8; 4].as_slice())
            .unwrap();
        txn.commit().unwrap();
        assert!(store.load_graph().unwrap().is_none());
    }

    #[test]
    fn full_rewrite_compacts_back_to_live_size() {
        let dir = tempfile::tempdir().unwrap();
        let facts: Vec<_> = (0..120)
            .map(|i| {
                let src: String = (0..12)
                    .map(|j| {
                        format!(
                            "pub fn f{i}_{j}() -> usize {{ let v = vec![1, 2, 3]; v.len() + {j} }}\n"
                        )
                    })
                    .collect();
                crate::extract::extract(&format!("src/m{i}.rs"), Lang::RUST, &src).unwrap()
            })
            .collect();
        let g = CodeGraph::build(&facts);

        let fresh_path = dir.path().join("fresh.redb");
        let mut fresh = GraphStore::open_or_create(&fresh_path).unwrap();
        fresh.save_full_graph(&g, dir.path()).unwrap();
        let fresh_size = fs::metadata(&fresh_path).unwrap().len();

        let rewrite_path = dir.path().join("rewrite.redb");
        let mut store = GraphStore::open_or_create(&rewrite_path).unwrap();
        store.save_full_graph(&g, dir.path()).unwrap();
        store.save_full_graph(&g, dir.path()).unwrap();
        let rewrite_size = fs::metadata(&rewrite_path).unwrap().len();
        assert!(
            rewrite_size < fresh_size + fresh_size / 2,
            "rewrite {rewrite_size} vs fresh {fresh_size}"
        );
        let loaded = store.load_graph().unwrap().expect("index still loads");
        assert_eq!(dump(&loaded), dump(&g));
    }

    #[test]
    fn test_garbage_index_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.redb");
        fs::write(&path, vec![0x5a; 8192]).unwrap();
        let store = GraphStore::open_or_create(&path).unwrap();
        assert!(store.load_graph().unwrap().is_none());
        assert!(dir.path().join("index.redb.old").is_file());
    }
}
