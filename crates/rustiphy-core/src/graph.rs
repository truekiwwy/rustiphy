//! Code graph with incremental, per-file updates.
//!
//! Invariant: resolving a file's refs reads only the file's own nodes and the
//! nodes named by its refs (targets, hints, modules, impl types), directly or
//! through re-exports. So when a file changes, only files whose refs mention an
//! added, removed or re-kinded name, or a name re-exporting one, need
//! re-resolution (`referrers`), and the result equals a cold build.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use petgraph::stable_graph::{EdgeIndex, NodeIndex, StableDiGraph};
use rayon::prelude::*;

use crate::error::CoreError;
use crate::extract::{FieldType, FileFacts, RawRef, RefSource, hash};
use crate::grammar::{Bare, ImportStyle};
use crate::imports::{Export, STAR, is_module, last_segment};
use crate::jsconfig::JsAliases;
use crate::lang::{Engine, Lang, LanguageRegistry};
use crate::model::{EdgeKind, Node, NodeKind};
use crate::outline::{FILE, PACKAGE, SAME_DIR, join_path};
use crate::scan::{Scan, Skipped, Stamp};
use crate::{community, scan};

/// Re-export hops followed: the walk recurses, and input must not decide how
/// deep. Real chains are a handful long.
const MAX_REEXPORT_HOPS: usize = 64;

/// Edge identity inside one in-memory graph.
pub type EdgeKey = (NodeIndex, NodeIndex, EdgeKind);
/// Edge identity by stable node ids: `(source, kind, target)`.
pub type EdgeId = (String, EdgeKind, String);

/// Names with at least this many candidates get a lazily built index.
const NAME_INDEX_MIN: usize = 32;

/// Std types whose own methods win over a project trait implemented for them. Sorted.
const RUST_STD_TYPES: &[&str] = &[
    "Arc", "BTreeMap", "BTreeSet", "Box", "Cell", "Cow", "HashMap", "HashSet", "Mutex", "Option",
    "Path", "PathBuf", "Rc", "RefCell", "Result", "RwLock", "String", "Vec", "VecDeque", "str",
];

/// JavaScript globals, sorted. A receiver with one of these names is the global
/// unless the file defines or imports the name.
const JS_GLOBALS: &[&str] = &[
    "Array",
    "ArrayBuffer",
    "Atomics",
    "BigInt",
    "Boolean",
    "Buffer",
    "Bun",
    "Date",
    "Deno",
    "Error",
    "Function",
    "Headers",
    "Intl",
    "JSON",
    "Map",
    "Math",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "Reflect",
    "RegExp",
    "Request",
    "Response",
    "Set",
    "String",
    "Symbol",
    "URL",
    "WeakMap",
    "WeakSet",
    "console",
    "crypto",
    "document",
    "globalThis",
    "localStorage",
    "navigator",
    "performance",
    "process",
    "sessionStorage",
    "window",
];

/// Methods of the built-in JavaScript objects, sorted. Called on an untyped
/// receiver they almost never mean a repository symbol that shares the name.
const JS_STD_METHODS: &[&str] = &[
    "add",
    "all",
    "allSettled",
    "any",
    "append",
    "apply",
    "at",
    "bind",
    "call",
    "catch",
    "charAt",
    "charCodeAt",
    "clear",
    "clone",
    "concat",
    "delete",
    "endsWith",
    "entries",
    "every",
    "exec",
    "fill",
    "filter",
    "finally",
    "find",
    "findIndex",
    "findLast",
    "flat",
    "flatMap",
    "forEach",
    "from",
    "get",
    "getAll",
    "has",
    "includes",
    "indexOf",
    "isArray",
    "join",
    "json",
    "keys",
    "lastIndexOf",
    "localeCompare",
    "map",
    "match",
    "matchAll",
    "now",
    "padEnd",
    "padStart",
    "pop",
    "push",
    "reduce",
    "reduceRight",
    "repeat",
    "replace",
    "replaceAll",
    "reverse",
    "set",
    "shift",
    "slice",
    "some",
    "sort",
    "splice",
    "split",
    "startsWith",
    "substring",
    "text",
    "then",
    "toFixed",
    "toISOString",
    "toJSON",
    "toLowerCase",
    "toString",
    "toUpperCase",
    "trim",
    "trimEnd",
    "trimStart",
    "unshift",
    "valueOf",
    "values",
];

/// Rust methods found on most std types, sorted. Called on an untyped receiver
/// they almost never mean a repository symbol that shares the name.
const RUST_STD_METHODS: &[&str] = &[
    "all",
    "and_then",
    "any",
    "append",
    "as_bytes",
    "as_deref",
    "as_mut",
    "as_ref",
    "as_slice",
    "as_str",
    "borrow",
    "borrow_mut",
    "bytes",
    "chain",
    "chars",
    "chunks",
    "clear",
    "clone",
    "cloned",
    "cmp",
    "collect",
    "contains",
    "contains_key",
    "copied",
    "count",
    "dedup",
    "drain",
    "ends_with",
    "entry",
    "enumerate",
    "eq",
    "err",
    "expect",
    "extend",
    "filter",
    "filter_map",
    "find",
    "first",
    "flat_map",
    "flatten",
    "flush",
    "fmt",
    "fold",
    "for_each",
    "get",
    "get_mut",
    "get_or_insert_with",
    "hash",
    "insert",
    "into",
    "into_iter",
    "is_empty",
    "is_err",
    "is_none",
    "is_ok",
    "is_some",
    "iter",
    "iter_mut",
    "join",
    "keys",
    "last",
    "len",
    "lines",
    "lock",
    "map",
    "map_err",
    "map_or",
    "map_or_else",
    "max",
    "min",
    "next",
    "ok",
    "ok_or",
    "ok_or_else",
    "or_default",
    "or_else",
    "or_insert",
    "parse",
    "partial_cmp",
    "peek",
    "pop",
    "position",
    "push",
    "push_str",
    "read",
    "recv",
    "remove",
    "replace",
    "resize",
    "retain",
    "rev",
    "send",
    "skip",
    "sort",
    "sort_by",
    "sort_by_key",
    "split",
    "starts_with",
    "sum",
    "swap",
    "take",
    "to_lowercase",
    "to_owned",
    "to_string",
    "to_vec",
    "trim",
    "truncate",
    "try_from",
    "try_into",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "unwrap_or_else",
    "values",
    "windows",
    "with_capacity",
    "write",
    "zip",
];

#[derive(Debug, Clone)]
pub(crate) struct FileState {
    pub(crate) lang: Lang,
    pub(crate) engine: Engine,
    /// File node first, then symbols in extraction order.
    pub(crate) nodes: Vec<NodeIndex>,
    pub(crate) contains: Vec<(usize, usize)>,
    pub(crate) refs: Vec<RawRef>,
    pub(crate) exports: Vec<Export>,
    /// JS/TS class -> field -> declared type rewritten through imports.
    pub(crate) fields: BTreeMap<String, BTreeMap<String, FieldType>>,
    /// JS/TS type alias -> type rewritten through imports.
    pub(crate) aliases: BTreeMap<String, FieldType>,
    /// Edges resolved from this file's contains pairs and refs.
    pub(crate) produced: BTreeSet<EdgeKey>,
    /// Disk state the facts were extracted from; `None` forces a re-read.
    pub(crate) stamp: Option<Stamp>,
}

/// Candidates of one frequent name, split by path segment and by file.
#[derive(Debug, Default)]
struct NameIndex {
    by_segment: HashMap<String, Vec<NodeIndex>>,
    by_path: HashMap<String, Vec<NodeIndex>>,
}

#[derive(Debug, Default)]
pub struct CodeGraph {
    /// Languages known for the repository.
    pub(crate) registry: Arc<LanguageRegistry>,
    /// Fingerprint of the registry the files were extracted with.
    pub(crate) extracted_with: String,
    /// Files left out of the graph, and why.
    pub(crate) skipped: BTreeMap<String, Skipped>,
    /// Entries of `skipped` that changed since they were last persisted.
    skips_changed: BTreeSet<String>,
    graph: StableDiGraph<Node, EdgeKind>,
    /// Ordered, so community detection gets a canonical node order for free.
    ids: BTreeMap<String, NodeIndex>,
    names: HashMap<String, Vec<NodeIndex>>,
    /// `Function` nodes directly under a file or module.
    free: HashSet<NodeIndex>,
    /// Language per node index, for resolution without re-parsing paths.
    langs: Vec<Lang>,
    pub(crate) files: BTreeMap<String, FileState>,
    /// Name -> files whose refs mention it as target, hint or impl type. A
    /// path is shared by all the names of its file.
    referrers: HashMap<String, HashSet<Arc<str>>>,
    /// Exposed name -> Rust files re-exporting something under it. Other
    /// languages name the module they import from, so they need no index.
    exporters: HashMap<String, BTreeSet<String>>,
    /// Edge -> graph index and number of files producing it.
    edges: HashMap<EdgeKey, (EdgeIndex, u32)>,
    communities: HashMap<NodeIndex, u32>,
    name_index: HashMap<String, NameIndex>,
    restamped: BTreeSet<String>,
}

/// What an update changed. `delta` lists what must be persisted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UpdateStats {
    pub nodes_added: usize,
    /// Nodes whose content hash changed. Line-only moves are persisted but not counted.
    pub nodes_changed: usize,
    pub nodes_removed: usize,
    pub edges_added: usize,
    pub edges_removed: usize,
    pub communities_recomputed: bool,
    pub delta: Delta,
}

impl UpdateStats {
    pub fn is_unchanged(&self) -> bool {
        self.delta == Delta::default()
    }

    /// Adds the changes of another file to this batch.
    pub(crate) fn merge(&mut self, other: UpdateStats) {
        self.nodes_added += other.nodes_added;
        self.nodes_changed += other.nodes_changed;
        self.nodes_removed += other.nodes_removed;
        self.edges_added += other.edges_added;
        self.edges_removed += other.edges_removed;
        self.communities_recomputed |= other.communities_recomputed;
        self.delta.files.extend(other.delta.files);
        self.delta.nodes.extend(other.delta.nodes);
        self.delta.removed_nodes.extend(other.delta.removed_nodes);
        self.delta.skipped.extend(other.delta.skipped);
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Delta {
    /// File records to rewrite, or to delete when the file left the graph.
    pub files: BTreeSet<String>,
    /// Node ids to upsert.
    pub nodes: BTreeSet<String>,
    pub removed_nodes: BTreeSet<String>,
    /// Skipped files to record, or to forget.
    pub skipped: BTreeSet<String>,
}

impl CodeGraph {
    /// Builds the graph from extracted files. The result depends only on the
    /// set of files, not on their order or on update history.
    pub fn build(files: &[FileFacts]) -> Self {
        let mut g = Self::assemble(files.iter().cloned());
        g.communities = community::detect(&g);
        g
    }

    /// [`Self::build`] for a scanned repository: later updates keep to its
    /// languages and remember the files it left out.
    pub fn from_scan(scan: &Scan) -> Self {
        Self::build(&scan.files).adopt(scan)
    }

    /// [`Self::from_scan`] that empties `scan.files` instead of copying them,
    /// which would double the peak memory of a build.
    pub fn take_scan(scan: &mut Scan) -> Self {
        let mut g = Self::assemble(std::mem::take(&mut scan.files));
        g.communities = community::detect(&g);
        g.adopt(scan)
    }

    fn adopt(mut self, scan: &Scan) -> Self {
        self.extracted_with = scan.registry.fingerprint().to_owned();
        self.registry = Arc::clone(&scan.registry);
        self.skipped = scan.skipped.clone();
        self
    }

    /// Rebuilds a graph from persisted facts, keeping stored communities.
    pub(crate) fn restore(files: Vec<FileFacts>, communities: &HashMap<String, u32>) -> Self {
        let mut g = Self::assemble(files);
        g.communities = g
            .graph
            .node_indices()
            .filter_map(|i| Some((i, *communities.get(&g.graph[i].id)?)))
            .collect();
        g
    }

    fn assemble(files: impl IntoIterator<Item = FileFacts>) -> Self {
        let files: Vec<FileFacts> = files.into_iter().collect();
        let node_count: usize = files.iter().map(|f| f.nodes.len()).sum();
        let ref_count: usize = files.iter().map(|f| f.refs.len()).sum();
        let mut g = Self {
            // Edges are reserved once resolved: far fewer than the references.
            graph: StableDiGraph::with_capacity(node_count, 0),
            names: HashMap::with_capacity(node_count),
            free: HashSet::with_capacity(node_count / 4),
            langs: Vec::with_capacity(node_count),
            referrers: HashMap::with_capacity(ref_count.min(node_count)),
            registry: LanguageRegistry::builtin(),
            ..Self::default()
        };
        g.extracted_with = g.registry.fingerprint().to_owned();
        for f in files {
            g.register(f);
        }
        let paths: Vec<String> = g.files.keys().cloned().collect();
        let resolved: Vec<(String, BTreeSet<EdgeKey>)> = {
            let graph = &g;
            paths
                .into_par_iter()
                .map_init(HashMap::new, |name_index, p| {
                    let set = Resolver {
                        g: graph,
                        name_index,
                    }
                    .file(&p);
                    (p, set)
                })
                .collect()
        };
        let edge_count = resolved.iter().map(|(_, s)| s.len()).sum();
        g.edges.reserve(edge_count);
        g.graph.reserve_edges(edge_count);
        for (p, set) in resolved {
            for &e in &set {
                g.inc(e);
            }
            g.state_mut(&p).produced = set;
        }
        g
    }

    pub fn graph(&self) -> &StableDiGraph<Node, EdgeKind> {
        &self.graph
    }

    pub fn index_of(&self, id: &str) -> Option<NodeIndex> {
        self.ids.get(id).copied()
    }

    /// Every node, in id order.
    pub fn nodes_by_id(&self) -> impl Iterator<Item = NodeIndex> + '_ {
        self.ids.values().copied()
    }

    /// Nodes whose short name is `name`.
    pub fn by_name(&self, name: &str) -> &[NodeIndex] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }

    /// Community label per node, see [`community::detect`].
    pub fn communities(&self) -> &HashMap<NodeIndex, u32> {
        &self.communities
    }

    /// Indexed file paths, sorted.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Adds a node of another graph, or a synthetic one, for a federated view.
    /// Such a graph has no file records: it is rebuilt, never updated.
    pub(crate) fn add_foreign(&mut self, node: Node, lang: Lang, community: u32) -> NodeIndex {
        let ix = self.insert(node, lang);
        self.communities.insert(ix, community);
        ix
    }

    pub(crate) fn connect(&mut self, from: NodeIndex, to: NodeIndex, kind: EdgeKind) {
        self.graph.add_edge(from, to, kind);
    }

    /// The symbol a Python or JavaScript importer of the file `rel` gets for `target`.
    pub(crate) fn exposed(&self, rel: &str, target: &str) -> Option<NodeIndex> {
        let file = *self.files.get(rel)?.nodes.first()?;
        let resolver = Resolver {
            g: self,
            name_index: &mut HashMap::new(),
        };
        let (mut seen, mut hits) = (HashSet::new(), BTreeSet::new());
        resolver.exposed_by(file, target, EdgeKind::Imports, 0, &mut seen, &mut hits);
        unique(hits.into_iter())
    }

    /// Follows the declared fields in `via` from `ty`, then finds `name` on
    /// the final type, through type aliases and inherited members.
    pub(crate) fn member_path(
        &self,
        ty: NodeIndex,
        via: &[String],
        name: &str,
        kind: EdgeKind,
    ) -> Option<NodeIndex> {
        let mut name_index = HashMap::new();
        Resolver {
            g: self,
            name_index: &mut name_index,
        }
        .member_path(ty, via, name, kind)
    }

    /// A top-level symbol `name` of the file `path`, directly or re-exported,
    /// looked up in `module` when the name came through an import.
    pub(crate) fn resolve_type_name(
        &self,
        path: &str,
        name: &str,
        module: Option<&str>,
    ) -> Option<NodeIndex> {
        let mut name_index = HashMap::new();
        Resolver {
            g: self,
            name_index: &mut name_index,
        }
        .resolve_name_in(path, name, module)
    }

    /// The declared fields of the class or interface `ty`, with its file path.
    pub(crate) fn fields_of(&self, ty: NodeIndex) -> Option<(&str, &BTreeMap<String, FieldType>)> {
        let n = &self.graph[ty];
        let fields = self.files.get(&n.path)?.fields.get(&n.name)?;
        Some((n.path.as_str(), fields))
    }

    /// What the type alias `ty` points to, with its file path.
    pub(crate) fn alias_of(&self, ty: NodeIndex) -> Option<(&str, &FieldType)> {
        let n = &self.graph[ty];
        let alias = self.files.get(&n.path)?.aliases.get(&n.name)?;
        Some((n.path.as_str(), alias))
    }

    /// Base types named by `ty`'s heritage clauses, as written in its file.
    pub(crate) fn heritage_of(&self, ty: NodeIndex) -> Vec<(String, String, Option<String>)> {
        let owner = &self.graph[ty];
        let Some(state) = self.files.get(&owner.path) else {
            return Vec::new();
        };
        let Some(pos) = state.nodes.iter().position(|&i| i == ty) else {
            return Vec::new();
        };
        state
            .refs
            .iter()
            .filter(|r| {
                matches!(r.kind, EdgeKind::Inherits | EdgeKind::Implements)
                    && r.source == RefSource::Local(pos)
            })
            .map(|r| (owner.path.clone(), r.target.clone(), r.module.clone()))
            .collect()
    }

    /// What `ty` itself declares as `name`, without inherited members.
    pub(crate) fn direct_member(
        &self,
        ty: NodeIndex,
        name: &str,
        kind: EdgeKind,
    ) -> Option<NodeIndex> {
        let mut name_index = HashMap::new();
        Resolver {
            g: self,
            name_index: &mut name_index,
        }
        .direct_member(ty, name, kind)
    }

    /// Smallest symbol of `rel` around a line, or its file node.
    pub(crate) fn enclosing(&self, rel: &str, line: u32) -> Option<NodeIndex> {
        let nodes = &self.files.get(rel)?.nodes;
        nodes[1..]
            .iter()
            .copied()
            .filter(|&i| (self.graph[i].start_line..=self.graph[i].end_line).contains(&line))
            .min_by_key(|&i| self.graph[i].end_line - self.graph[i].start_line)
            .or(nodes.first().copied())
    }

    pub fn has_file(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }

    /// Indexed and skipped file paths.
    pub(crate) fn tracked(&self) -> impl Iterator<Item = &str> {
        self.files().chain(self.skipped.keys().map(String::as_str))
    }

    pub fn registry(&self) -> &LanguageRegistry {
        &self.registry
    }

    /// Files left out of the graph, and why.
    pub fn skipped(&self) -> &BTreeMap<String, Skipped> {
        &self.skipped
    }

    /// Number of indexed files per engine, most precise first.
    pub fn engines(&self) -> BTreeMap<Engine, usize> {
        let mut out = BTreeMap::new();
        for state in self.files.values() {
            *out.entry(state.engine).or_default() += 1;
        }
        out
    }

    /// Language and engine of an indexed file.
    pub fn file_language(&self, rel: &str) -> Option<(Lang, Engine)> {
        self.files.get(rel).map(|s| (s.lang, s.engine))
    }

    /// Whether both graphs hold the same symbols for `rel`.
    pub(crate) fn same_file(&self, other: &Self, rel: &str) -> bool {
        let nodes = |g: &Self| {
            let state = g.files.get(rel)?;
            let nodes = state.nodes.iter().map(|&i| g.graph[i].clone());
            Some((state.engine, nodes.collect::<Vec<_>>()))
        };
        nodes(self) == nodes(other)
    }

    pub fn edge_id(&self, e: EdgeKey) -> EdgeId {
        (self.graph[e.0].id.clone(), e.2, self.graph[e.1].id.clone())
    }

    /// Brings `rel` in line with the file on disk under `root`: re-extracts it
    /// if its content hash changed, removes it if it is gone, excluded,
    /// ignored, minified or too large. Other files are never parsed.
    pub fn update_file(&mut self, root: &Path, rel: &str) -> Result<UpdateStats, CoreError> {
        let mut st = self.sync_file(root, rel)?;
        self.refresh_communities(&mut st);
        Ok(st)
    }

    /// [`Self::update_file`] without the community pass: callers batch files,
    /// then call [`Self::refresh_communities`] once.
    pub(crate) fn sync_file(&mut self, root: &Path, rel: &str) -> Result<UpdateStats, CoreError> {
        self.sync_file_with(root, rel, None)
    }

    pub(crate) fn sync_file_with(
        &mut self,
        root: &Path,
        rel: &str,
        aliases: Option<&JsAliases>,
    ) -> Result<UpdateStats, CoreError> {
        let abs = root.join(rel);
        if !self.registry.is_candidate(rel) {
            return Ok(self.drop_file(rel));
        }
        let indexed = self.files.contains_key(rel);
        let known = indexed || self.skipped.contains_key(rel);
        let meta = scan::plain_file(root, rel);
        let Some(meta) =
            meta.filter(|_| !scan::is_excluded(rel) && (known || scan::is_indexable(root, rel)))
        else {
            return Ok(self.drop_file(rel));
        };
        let stamp = Stamp::of(&meta);
        let last = match self.files.get(rel) {
            Some(state) => state.stamp,
            None => self.skipped.get(rel).and_then(|s| s.stamp),
        };
        if stamp.is_some() && last == stamp {
            return Ok(UpdateStats::default());
        }
        let text = match scan::read_text(&abs) {
            Ok(text) => text,
            Err(CoreError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                return Ok(self.drop_file(rel));
            }
            Err(e) => return self.skip_file(rel, e, stamp),
        };
        let src = &text.src;
        if indexed && self.graph[self.files[rel].nodes[0]].hash == hash(src) {
            // Same content under a new stamp: remember it so the next run skips the read.
            self.state_mut(rel).stamp = stamp;
            self.restamped.insert(rel.to_owned());
            return Ok(UpdateStats::default());
        }
        let loaded;
        let aliases = match aliases {
            Some(aliases) => aliases,
            None => {
                loaded = JsAliases::load(root);
                &loaded
            }
        };
        let mut facts = match scan::facts_of(rel, &abs, &text, &self.registry, Some(aliases)) {
            Ok(facts) => facts,
            Err(e) => return self.skip_file(rel, e, stamp),
        };
        facts.stamp = stamp;
        self.forget_skip(rel);
        Ok(self.replace(rel, Some(facts)))
    }

    /// Drops `rel` and remembers why, or passes `e` on when it is a failure.
    fn skip_file(
        &mut self,
        rel: &str,
        e: CoreError,
        stamp: Option<Stamp>,
    ) -> Result<UpdateStats, CoreError> {
        let skip = Skipped::of(&e, stamp).ok_or(e)?;
        let st = self.drop_file(rel);
        self.skipped.insert(rel.to_owned(), skip);
        self.skips_changed.insert(rel.to_owned());
        Ok(st)
    }

    fn forget_skip(&mut self, rel: &str) {
        if self.skipped.remove(rel).is_some() {
            self.skips_changed.insert(rel.to_owned());
        }
    }

    /// Files whose stamp changed without their content, to persist. Empties the set.
    pub fn take_restamped(&mut self) -> Delta {
        Delta {
            files: std::mem::take(&mut self.restamped),
            skipped: std::mem::take(&mut self.skips_changed),
            ..Delta::default()
        }
    }

    /// Drops every node of `rel` and the edges touching them.
    pub fn remove_file(&mut self, rel: &str) -> UpdateStats {
        let mut st = self.drop_file(rel);
        self.refresh_communities(&mut st);
        st
    }

    /// [`Self::remove_file`] without the community pass.
    pub(crate) fn drop_file(&mut self, rel: &str) -> UpdateStats {
        self.forget_skip(rel);
        if self.files.contains_key(rel) {
            self.replace(rel, None)
        } else {
            UpdateStats::default()
        }
    }

    fn state_mut(&mut self, path: &str) -> &mut FileState {
        self.files.get_mut(path).expect("file is registered")
    }

    fn insert(&mut self, node: Node, lang: Lang) -> NodeIndex {
        let (id, name) = (node.id.clone(), node.name.clone());
        let ix = self.graph.add_node(node);
        if ix.index() < self.langs.len() {
            self.langs[ix.index()] = lang;
        } else {
            self.langs.resize(ix.index() + 1, lang);
        }
        self.ids.insert(id, ix);
        self.names.entry(name).or_default().push(ix);
        ix
    }

    pub fn lang_of(&self, ix: NodeIndex) -> Lang {
        self.langs[ix.index()]
    }

    fn remove_node(&mut self, ix: NodeIndex) -> Option<Node> {
        let n = self.graph.remove_node(ix)?;
        self.ids.remove(&n.id);
        if let Some(v) = self.names.get_mut(&n.name) {
            v.retain(|&i| i != ix);
            if v.is_empty() {
                self.names.remove(&n.name);
            }
        }
        self.free.remove(&ix);
        self.communities.remove(&ix);
        Some(n)
    }

    fn register(&mut self, f: FileFacts) {
        let lang = f.lang;
        let free = free_flags(&f);
        let nodes = f
            .nodes
            .into_iter()
            .zip(free)
            .map(|(n, is_free)| {
                let ix = self.insert(n, lang);
                if is_free {
                    self.free.insert(ix);
                }
                ix
            })
            .collect();
        self.add_referrers(&f.path, &f.refs);
        self.add_exporters(&f.path, f.lang, &f.exports);
        self.files.insert(
            f.path,
            FileState {
                lang: f.lang,
                engine: f.engine,
                nodes,
                contains: f.contains,
                refs: f.refs,
                exports: f.exports,
                fields: f.fields,
                aliases: f.aliases,
                produced: BTreeSet::new(),
                stamp: f.stamp,
            },
        );
    }

    fn add_referrers(&mut self, path: &str, refs: &[RawRef]) {
        let shared: Arc<str> = path.into();
        let mut seen = HashSet::new();
        for name in refs.iter().flat_map(ref_names) {
            if !seen.insert(name) {
                continue;
            }
            match self.referrers.get_mut(name) {
                Some(set) => {
                    if !set.contains(path) {
                        set.insert(Arc::clone(&shared));
                    }
                }
                None => {
                    self.referrers
                        .insert(name.to_owned(), HashSet::from([Arc::clone(&shared)]));
                }
            }
        }
    }

    fn drop_referrers(&mut self, path: &str, refs: &[RawRef]) {
        for name in refs.iter().flat_map(ref_names) {
            if let Some(set) = self.referrers.get_mut(name) {
                set.remove(path);
                if set.is_empty() {
                    self.referrers.remove(name);
                }
            }
        }
    }

    fn add_exporters(&mut self, path: &str, lang: Lang, exports: &[Export]) {
        for e in exports.iter().filter(|_| lang == Lang::RUST) {
            match self.exporters.get_mut(&e.name) {
                Some(set) => {
                    if !set.contains(path) {
                        set.insert(path.to_owned());
                    }
                }
                None => {
                    self.exporters
                        .insert(e.name.clone(), BTreeSet::from([path.to_owned()]));
                }
            }
        }
    }

    fn drop_exporters(&mut self, path: &str, exports: &[Export]) {
        for e in exports {
            if let Some(set) = self.exporters.get_mut(&e.name) {
                set.remove(path);
                if set.is_empty() {
                    self.exporters.remove(&e.name);
                }
            }
        }
    }

    /// Adds to `names` every name that re-exports one of them, through any
    /// number of hops. Returns true when a wildcard is involved: it may expose
    /// anything, so every file is concerned.
    fn close_over_exports(&self, names: &mut BTreeSet<String>, changed: &[Export]) -> bool {
        let all = || {
            let kept = self.files.values().flat_map(|s| &s.exports);
            kept.chain(changed)
        };
        loop {
            let mut grown = false;
            for e in all() {
                let module = e.module.as_deref().map(last_segment);
                let hit = names.contains(&e.target) || module.is_some_and(|m| names.contains(m));
                if !hit || names.contains(&e.name) {
                    continue;
                }
                if e.name == STAR {
                    return true;
                }
                names.insert(e.name.clone());
                grown = true;
            }
            if !grown {
                return false;
            }
        }
    }

    /// Returns true when the edge is new to the graph.
    fn inc(&mut self, e: EdgeKey) -> bool {
        match self.edges.entry(e) {
            Entry::Occupied(mut o) => {
                o.get_mut().1 += 1;
                false
            }
            Entry::Vacant(v) => {
                v.insert((self.graph.add_edge(e.0, e.1, e.2), 1));
                true
            }
        }
    }

    /// Returns true when the last producer is gone and the edge was removed.
    fn dec(&mut self, e: EdgeKey) -> bool {
        let Some(slot) = self.edges.get_mut(&e) else {
            return false;
        };
        slot.1 -= 1;
        if slot.1 > 0 {
            return false;
        }
        if let Some((ix, _)) = self.edges.remove(&e) {
            self.graph.remove_edge(ix);
        }
        true
    }

    fn dec_recorded(&mut self, e: EdgeKey, st: &mut UpdateStats) {
        if self.dec(e) {
            st.edges_removed += 1;
        }
    }

    fn produce(&mut self, path: &str) -> BTreeSet<EdgeKey> {
        let mut name_index = std::mem::take(&mut self.name_index);
        let out = Resolver {
            g: self,
            name_index: &mut name_index,
        }
        .file(path);
        self.name_index = name_index;
        out
    }

    /// Replaces the facts of `path` (`None` removes the file) and re-resolves
    /// the files that depend on names it added, removed or re-kinded.
    /// Communities are left stale, see [`Self::refresh_communities`].
    fn replace(&mut self, path: &str, new: Option<FileFacts>) -> UpdateStats {
        let mut st = UpdateStats::default();
        let old = self.files.remove(path);
        let old_nodes = old.as_ref().map(|s| s.nodes.clone()).unwrap_or_default();
        let new_free = new.as_ref().map(free_flags).unwrap_or_default();

        let old_sigs: BTreeSet<(String, NodeKind, String, bool)> = old_nodes
            .iter()
            .map(|&i| {
                let n = &self.graph[i];
                (n.id.clone(), n.kind, n.name.clone(), self.free.contains(&i))
            })
            .collect();
        let new_sigs: BTreeSet<(String, NodeKind, String, bool)> = new
            .iter()
            .flat_map(|f| f.nodes.iter().zip(&new_free))
            .map(|(n, &fr)| (n.id.clone(), n.kind, n.name.clone(), fr))
            .collect();
        let mut affected: BTreeSet<String> = old_sigs
            .symmetric_difference(&new_sigs)
            .map(|s| s.2.clone())
            .collect();
        let old_exports: BTreeSet<&Export> = old.iter().flat_map(|s| &s.exports).collect();
        let new_exports: BTreeSet<&Export> = new.iter().flat_map(|f| &f.exports).collect();
        let changed_exports: Vec<Export> = old_exports
            .symmetric_difference(&new_exports)
            .map(|&e| e.clone())
            .collect();
        affected.extend(changed_exports.iter().map(|e| e.name.clone()));
        add_fields_diff(
            old.as_ref().map(|s| &s.fields),
            new.as_ref().map(|f| &f.fields),
            &mut affected,
        );
        add_aliases_diff(
            old.as_ref().map(|s| &s.aliases),
            new.as_ref().map(|f| &f.aliases),
            &mut affected,
        );
        let ref_sig = |r: &RawRef| format!("{r:?}");
        let old_refs: BTreeSet<String> = old.iter().flat_map(|s| &s.refs).map(ref_sig).collect();
        let new_refs: BTreeSet<String> = new.iter().flat_map(|f| &f.refs).map(ref_sig).collect();
        if old_refs != new_refs {
            for r in old
                .iter()
                .flat_map(|s| &s.refs)
                .chain(new.iter().flat_map(|f| &f.refs))
            {
                affected.extend(ref_names(r).map(str::to_owned));
            }
            for (_, kind, name, _) in old_sigs.iter().chain(new_sigs.iter()) {
                if kind.is_type_scope() || *kind == NodeKind::Type {
                    affected.insert(name.clone());
                }
            }
        }
        // The file's own exports count too: `self.files` no longer holds it.
        let own: Vec<Export> = old_exports
            .union(&new_exports)
            .map(|&e| e.clone())
            .collect();
        let everything = affected.contains(STAR) || self.close_over_exports(&mut affected, &own);
        let candidates: BTreeSet<&str> = if everything {
            self.files.keys().map(String::as_str).collect()
        } else {
            let names = affected.iter();
            names
                .filter_map(|n| self.referrers.get(n))
                .flatten()
                .map(|p| &**p)
                .collect()
        };
        let redo: BTreeSet<String> = candidates
            .into_iter()
            .filter(|&p| p != path && self.files.contains_key(p))
            .map(str::to_owned)
            .collect();

        // Edges touching vanishing nodes come only from `path` or from `redo`
        // (their refs name the vanishing node), so purge them before removal.
        let new_ids: HashSet<&str> = new_sigs.iter().map(|s| s.0.as_str()).collect();
        let doomed: HashSet<NodeIndex> = old_nodes
            .iter()
            .copied()
            .filter(|&i| !new_ids.contains(self.graph[i].id.as_str()))
            .collect();
        let mut produced = old.as_ref().map(|s| s.produced.clone()).unwrap_or_default();
        if !doomed.is_empty() {
            let touches = |e: &EdgeKey| doomed.contains(&e.0) || doomed.contains(&e.1);
            let mut gone: Vec<EdgeKey> = produced.iter().copied().filter(touches).collect();
            produced.retain(|e| !touches(e));
            for p in &redo {
                let s = self.state_mut(p);
                gone.extend(s.produced.iter().copied().filter(touches));
                s.produced.retain(|e| !touches(e));
            }
            for e in gone {
                self.dec_recorded(e, &mut st);
            }
            debug_assert!(self.edges.keys().all(|e| !touches(e)));
            for &ix in &doomed {
                if let Some(n) = self.remove_node(ix) {
                    st.nodes_removed += 1;
                    st.delta.removed_nodes.insert(n.id);
                }
            }
        }

        let kept: HashMap<String, NodeIndex> = old_nodes
            .iter()
            .filter(|i| !doomed.contains(i))
            .map(|&i| (self.graph[i].id.clone(), i))
            .collect();
        if let Some(old) = &old {
            self.drop_referrers(path, &old.refs);
            self.drop_exporters(path, &old.exports);
        }
        match new {
            Some(f) => {
                let lang = f.lang;
                let mut nodes = Vec::with_capacity(f.nodes.len());
                for (n, is_free) in f.nodes.into_iter().zip(new_free) {
                    let ix = match kept.get(&n.id) {
                        Some(&ix) => {
                            let cur = &mut self.graph[ix];
                            if *cur != n {
                                if cur.hash != n.hash {
                                    st.nodes_changed += 1;
                                }
                                st.delta.nodes.insert(n.id.clone());
                                *cur = n;
                            }
                            ix
                        }
                        None => {
                            st.nodes_added += 1;
                            st.delta.nodes.insert(n.id.clone());
                            self.insert(n, lang)
                        }
                    };
                    if is_free {
                        self.free.insert(ix);
                    } else {
                        self.free.remove(&ix);
                    }
                    nodes.push(ix);
                }
                self.add_referrers(path, &f.refs);
                self.add_exporters(path, f.lang, &f.exports);
                self.files.insert(
                    path.to_owned(),
                    FileState {
                        lang: f.lang,
                        engine: f.engine,
                        nodes,
                        contains: f.contains,
                        refs: f.refs,
                        exports: f.exports,
                        fields: f.fields,
                        aliases: f.aliases,
                        produced,
                        stamp: f.stamp,
                    },
                );
            }
            None => {
                // Left over: impl edges sourced at other files' types.
                for e in produced {
                    self.dec_recorded(e, &mut st);
                }
            }
        }
        for name in &affected {
            self.name_index.remove(name);
        }
        st.delta.files.insert(path.to_owned());

        let mut targets: Vec<String> = redo.into_iter().collect();
        if self.files.contains_key(path) {
            targets.push(path.to_owned());
        }
        let fresh: Vec<(String, BTreeSet<EdgeKey>)> = targets
            .into_iter()
            .map(|p| {
                let set = self.produce(&p);
                (p, set)
            })
            .collect();
        // Increments first, so an edge moving between files is never dropped and re-added.
        for (p, set) in &fresh {
            let added: Vec<EdgeKey> = set.difference(&self.files[p].produced).copied().collect();
            for e in added {
                if self.inc(e) {
                    st.edges_added += 1;
                }
            }
        }
        for (p, set) in &fresh {
            let removed: Vec<EdgeKey> = self.files[p].produced.difference(set).copied().collect();
            for e in removed {
                self.dec_recorded(e, &mut st);
            }
        }
        for (p, set) in fresh {
            let s = self.state_mut(&p);
            if s.produced != set {
                s.produced = set;
                st.delta.files.insert(p);
            }
        }

        st
    }

    /// Recomputes communities when `st` changed the topology, and records the relabeled nodes.
    pub(crate) fn refresh_communities(&mut self, st: &mut UpdateStats) {
        if st.nodes_added + st.nodes_removed + st.edges_added + st.edges_removed == 0 {
            return;
        }
        let fresh = community::detect(self);
        for (ix, c) in &fresh {
            if self.communities.get(ix) != Some(c) {
                st.delta.nodes.insert(self.graph[*ix].id.clone());
            }
        }
        self.communities = fresh;
        st.communities_recomputed = true;
    }
}

fn ref_names(r: &RawRef) -> impl Iterator<Item = &str> {
    let named = match &r.source {
        RefSource::Named(ty) => Some(ty.as_str()),
        RefSource::Local(_) => None,
    };
    let module = r.module.as_deref().map(last_segment);
    [Some(r.target.as_str()), r.hint.as_deref(), module, named]
        .into_iter()
        .flatten()
        .chain(r.via.iter().map(String::as_str))
}

fn add_fields_diff(
    old: Option<&BTreeMap<String, BTreeMap<String, FieldType>>>,
    new: Option<&BTreeMap<String, BTreeMap<String, FieldType>>>,
    affected: &mut BTreeSet<String>,
) {
    let mut classes: BTreeSet<&str> = BTreeSet::new();
    for map in [old, new].into_iter().flatten() {
        classes.extend(map.keys().map(String::as_str));
    }
    for class in classes {
        let before = old.and_then(|m| m.get(class));
        let after = new.and_then(|m| m.get(class));
        if before == after {
            continue;
        }
        affected.insert(class.to_owned());
        for map in [before, after].into_iter().flatten() {
            for (field, ty) in map {
                affected.insert(field.clone());
                affected.insert(ty.name.clone());
            }
        }
    }
}

fn add_aliases_diff(
    old: Option<&BTreeMap<String, FieldType>>,
    new: Option<&BTreeMap<String, FieldType>>,
    affected: &mut BTreeSet<String>,
) {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for map in [old, new].into_iter().flatten() {
        names.extend(map.keys().map(String::as_str));
    }
    for name in names {
        let before = old.and_then(|m| m.get(name));
        let after = new.and_then(|m| m.get(name));
        if before == after {
            continue;
        }
        affected.insert(name.to_owned());
        for ft in [before, after].into_iter().flatten() {
            affected.insert(ft.name.clone());
        }
    }
}

fn free_flags(f: &FileFacts) -> Vec<bool> {
    let mut parent = vec![None; f.nodes.len()];
    for &(p, c) in &f.contains {
        parent[c] = Some(p);
    }
    f.nodes
        .iter()
        .zip(&parent)
        .map(|(n, p)| {
            matches!(n.kind, NodeKind::Function | NodeKind::Macro)
                && p.is_some_and(|p| matches!(f.nodes[p].kind, NodeKind::File | NodeKind::Module))
        })
        .collect()
}

/// What one file can see while resolving its refs.
struct FileCtx<'g> {
    lang: Lang,
    path: &'g str,
    /// Dedicated extractor and rules; the others resolve through [`Resolver::placed`].
    core: bool,
    /// A bare call may reach the only free function of that name.
    global: bool,
    local: HashMap<&'g str, Vec<NodeIndex>>,
    /// Local names plus imported names and modules: receivers named after
    /// these are types or modules, not untyped locals.
    known: HashSet<&'g str>,
    imported: BTreeSet<&'g str>,
    /// JavaScript: `(name, module)` of an import to what it resolves to.
    types: HashMap<(&'g str, &'g str), NodeIndex>,
}

/// Name to resolve, with its receiver information.
struct Query<'a> {
    target: &'a str,
    hint: Option<&'a str>,
    member: bool,
    typed: bool,
}

struct Resolver<'g, 'c> {
    g: &'g CodeGraph,
    name_index: &'c mut HashMap<String, NameIndex>,
}

impl<'g> Resolver<'g, '_> {
    fn file(&mut self, path: &str) -> BTreeSet<EdgeKey> {
        let g = self.g;
        let (path, state) = g.files.get_key_value(path).expect("file is registered");
        let mut out: BTreeSet<EdgeKey> = state
            .contains
            .iter()
            .map(|&(p, c)| (state.nodes[p], state.nodes[c], EdgeKind::Contains))
            .collect();
        let mut ctx = FileCtx {
            lang: state.lang,
            path,
            core: state.lang.is_core(),
            global: state.lang.is_core()
                || state.engine == Engine::TreeSitter
                    && g.registry
                        .query(state.lang)
                        .is_some_and(|q| q.bare == Bare::Global),
            local: HashMap::new(),
            known: HashSet::new(),
            imported: BTreeSet::new(),
            types: HashMap::new(),
        };
        let parents: HashSet<usize> = state.contains.iter().map(|&(p, _)| p).collect();
        for (i, &ix) in state.nodes.iter().enumerate() {
            let n = &g.graph[ix];
            ctx.local.entry(&n.name).or_default().push(ix);
            // `TABLE.get()` calls a method of the constant's type, which is unknown,
            // unless the constant is an object holding its own methods.
            if n.kind != NodeKind::Const || parents.contains(&i) {
                ctx.known.insert(&n.name);
            }
        }
        let (imports, others): (Vec<&RawRef>, Vec<&RawRef>) =
            state.refs.iter().partition(|r| r.kind == EdgeKind::Imports);
        for r in &imports {
            if let Some(module) = &r.module {
                ctx.known.insert(&r.target);
                ctx.known.extend(r.hint.as_deref());
                if !ctx.core {
                    let to = self.placed(r, module, &ctx);
                    ctx.imported.extend(to.map(|i| g.graph[i].path.as_str()));
                    continue;
                }
                let files = self.module_files(module, ctx.lang);
                if !files.is_empty() || module.starts_with('/') {
                    ctx.imported
                        .extend(files.iter().map(|&i| g.graph[i].path.as_str()));
                    continue;
                }
            }
            for name in [Some(r.target.as_str()), r.hint.as_deref()]
                .into_iter()
                .flatten()
            {
                ctx.known.insert(name);
                ctx.imported.extend(
                    g.by_name(name)
                        .iter()
                        .map(|&i| &g.graph[i])
                        .filter(|n| matches!(n.kind, NodeKind::File | NodeKind::Module))
                        .map(|n| n.path.as_str()),
                );
            }
        }
        let direct: Vec<(&RawRef, Option<NodeIndex>)> = imports
            .into_iter()
            .map(|r| (r, self.resolve_direct(r, &ctx)))
            .collect();
        // Only direct imports open their file to guesses on untyped receivers: with
        // re-exports, `tensor.dtype()` would match any type of the crate behind them.
        for (r, to) in direct.iter().filter_map(|&(r, to)| Some((r, to?))) {
            ctx.imported.insert(g.graph[to].path.as_str());
            if let Some(module) = &r.module {
                ctx.types.insert((&r.target, module), to);
            }
        }
        let resolved: Vec<(&RawRef, NodeIndex)> = direct
            .into_iter()
            .filter_map(|(r, to)| Some((r, to.or_else(|| self.resolve_reexport(r, &ctx))?)))
            .collect();
        let resolved = resolved.into_iter().chain(
            others
                .into_iter()
                .filter_map(|r| Some((r, self.resolve_ref(r, &ctx)?)))
                .collect::<Vec<_>>(),
        );
        for (r, to) in resolved {
            let from = match &r.source {
                RefSource::Local(i) => Some(state.nodes[*i]),
                RefSource::Named(ty) => self.resolve(
                    Query {
                        target: ty,
                        hint: None,
                        member: false,
                        typed: false,
                    },
                    &ctx,
                    &NodeKind::is_type_scope,
                    &|_| false,
                ),
            };
            // A constant naming itself is its own definition.
            // `logout() { return portal.logout(); }` delegates to another object.
            let delegates = is_js(ctx.lang)
                && r.member
                && !r.typed
                && !r.hint.as_deref().is_some_and(|h| ctx.known.contains(h));
            let recursive = r.kind != EdgeKind::Uses && !delegates;
            if let Some(from) = from.filter(|&f| f != to || recursive) {
                out.insert((from, to, r.kind));
            }
        }
        out
    }

    fn member_path(
        &self,
        ty: NodeIndex,
        via: &[String],
        name: &str,
        kind: EdgeKind,
    ) -> Option<NodeIndex> {
        let mut seen = HashSet::new();
        let mut cur = self.resolve_alias(ty)?;
        for field in via {
            let (path, ft) = self.field_type(cur, field, &mut seen)?;
            cur = self.resolve_type_in(path, ft)?;
            cur = self.resolve_alias(cur)?;
        }
        self.member_in(cur, name, kind, &mut seen)
    }

    /// Whether a field of the chain has a declared type the graph does not hold,
    /// rather than no declared type.
    fn leaves_graph(&self, ty: NodeIndex, via: &[String]) -> bool {
        let mut cur = ty;
        for field in via {
            let Some((path, ft)) = self.field_type(cur, field, &mut HashSet::new()) else {
                return false;
            };
            let next = self.resolve_type_in(path, ft);
            match next.and_then(|ty| self.resolve_alias(ty)) {
                Some(ty) => cur = ty,
                None => return true,
            }
        }
        false
    }

    fn resolve_alias(&self, ty: NodeIndex) -> Option<NodeIndex> {
        let mut seen = HashSet::new();
        let mut cur = ty;
        loop {
            let node: &'g Node = &self.g.graph[cur];
            if node.kind != NodeKind::Type {
                return Some(cur);
            }
            if !seen.insert(cur) {
                return None;
            }
            let state: &'g FileState = self.g.files.get(&node.path)?;
            // `type Headers = { get(): string }` names no other type: it holds its members.
            let Some(ft) = state.aliases.get(&node.name) else {
                return Some(cur);
            };
            cur = self.resolve_type_in(&node.path, ft)?;
        }
    }

    fn resolve_type_in(&self, path: &'g str, ft: &'g FieldType) -> Option<NodeIndex> {
        self.resolve_name_in(path, &ft.name, ft.module.as_deref())
    }

    fn resolve_name_in(&self, path: &str, name: &str, module: Option<&str>) -> Option<NodeIndex> {
        let state: &'g FileState = self.g.files.get(path)?;
        let file = *state.nodes.first()?;
        let (mut seen, mut hits) = (HashSet::new(), BTreeSet::new());
        match module {
            Some(module) => {
                for f in self.module_files(module, state.lang) {
                    self.exposed_by(f, name, EdgeKind::Imports, 0, &mut seen, &mut hits);
                }
            }
            None => self.exposed_by(file, name, EdgeKind::Imports, 0, &mut seen, &mut hits),
        }
        unique(hits.into_iter())
    }

    fn field_type(
        &self,
        ty: NodeIndex,
        field: &str,
        seen: &mut HashSet<NodeIndex>,
    ) -> Option<(&'g str, &'g FieldType)> {
        let ty = self.resolve_alias(ty)?;
        if !seen.insert(ty) {
            return None;
        }
        let out = self.field_type_inner(ty, field, seen);
        seen.remove(&ty);
        out
    }

    fn field_type_inner(
        &self,
        ty: NodeIndex,
        field: &str,
        seen: &mut HashSet<NodeIndex>,
    ) -> Option<(&'g str, &'g FieldType)> {
        let owner: &'g Node = &self.g.graph[ty];
        let state: &'g FileState = self.g.files.get(&owner.path)?;
        if let Some(ft) = state.fields.get(&owner.name).and_then(|m| m.get(field)) {
            return Some((&owner.path, ft));
        }
        for base in self.heritage_types(ty) {
            if let Some(found) = self.field_type(base, field, seen) {
                return Some(found);
            }
        }
        None
    }

    fn heritage_types(&self, ty: NodeIndex) -> Vec<NodeIndex> {
        let owner: &'g Node = &self.g.graph[ty];
        let Some(state): Option<&'g FileState> = self.g.files.get(&owner.path) else {
            return Vec::new();
        };
        let Some(pos) = state.nodes.iter().position(|&i| i == ty) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for r in &state.refs {
            if !matches!(r.kind, EdgeKind::Inherits | EdgeKind::Implements)
                || r.source != RefSource::Local(pos)
            {
                continue;
            }
            if let Some(base) = self.resolve_name_in(&owner.path, &r.target, r.module.as_deref()) {
                out.push(base);
            }
        }
        out
    }

    fn member_in(
        &self,
        ty: NodeIndex,
        name: &str,
        kind: EdgeKind,
        seen: &mut HashSet<NodeIndex>,
    ) -> Option<NodeIndex> {
        let ty = self.resolve_alias(ty)?;
        if !seen.insert(ty) {
            return None;
        }
        let out = self.member_inner(ty, name, kind, seen);
        seen.remove(&ty);
        out
    }

    fn member_inner(
        &self,
        ty: NodeIndex,
        name: &str,
        kind: EdgeKind,
        seen: &mut HashSet<NodeIndex>,
    ) -> Option<NodeIndex> {
        if let Some(found) = self.direct_member(ty, name, kind) {
            return Some(found);
        }
        for base in self.heritage_types(ty) {
            if let Some(found) = self.member_in(base, name, kind, seen) {
                return Some(found);
            }
        }
        None
    }

    fn direct_member(&self, ty: NodeIndex, name: &str, kind: EdgeKind) -> Option<NodeIndex> {
        let g = self.g;
        let owner = &g.graph[ty];
        // A function stands for the object it returns, see `ReturnType` in `extract`.
        if !is_type_like(owner.kind) && owner.kind != NodeKind::Function {
            return None;
        }
        let node = |i: NodeIndex| &g.graph[i];
        g.by_name(name)
            .iter()
            .copied()
            .filter(|&i| {
                let n = node(i);
                let prefix = n.qualified_name.strip_suffix(name);
                n.path == owner.path
                    && kind.accepts(n.kind)
                    && prefix
                        .and_then(|p| p.strip_suffix('.'))
                        .is_some_and(|p| p == owner.qualified_name)
            })
            .min_by(|&a, &b| node(a).id.cmp(&node(b).id))
    }

    fn resolve_ref(&mut self, r: &'g RawRef, ctx: &FileCtx) -> Option<NodeIndex> {
        self.resolve_direct(r, ctx)
            .or_else(|| self.resolve_reexport(r, ctx))
    }

    fn resolve_direct(&mut self, r: &'g RawRef, ctx: &FileCtx) -> Option<NodeIndex> {
        let g = self.g;
        if let Some(module) = r.module.as_deref().filter(|_| !ctx.core) {
            return self.placed(r, module, ctx);
        }
        // `this.method()` in JavaScript: the receiver is the enclosing class,
        // which may inherit the method from a base class.
        if !r.typed && is_js(ctx.lang) && !r.member && r.module.is_none() {
            if let Some(hint) = r.hint.as_deref() {
                let named = ctx
                    .local
                    .get(hint)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&i| is_type_like(g.graph[i].kind));
                if let Some(ty) = unique(named) {
                    if let Some(own) = g.member_path(ty, &r.via, &r.target, r.kind) {
                        return Some(own);
                    }
                }
            }
        }
        let js_typed = r.typed && ctx.lang != Lang::RUST;
        if js_typed {
            let name = r.hint.as_deref()?;
            let ty = match &r.module {
                Some(module) => ctx.types.get(&(name, module.as_str())).copied(),
                None => {
                    let named = ctx.local.get(name).into_iter().flatten().copied();
                    unique(named.filter(|&i| is_type_like(g.graph[i].kind)))
                }
            };
            // A type from outside the repository: its methods are not here either.
            let ty = ty?;
            if let Some(own) = g.member_path(ty, &r.via, &r.target, r.kind) {
                return Some(own);
            }
            // Guessing the method of a type from outside the repository would link it
            // to an unrelated class, and so would guessing one built-in objects have.
            let builtin = JS_STD_METHODS.binary_search(&r.target.as_str()).is_ok();
            if g.graph()[ty].kind == NodeKind::Type
                || !r.via.is_empty() && (builtin || self.leaves_graph(ty, &r.via))
            {
                return None;
            }
        } else if let Some(module) = &r.module {
            let mut files = self.module_files(module, ctx.lang);
            if files.is_empty() && ctx.lang == Lang::PYTHON && r.kind == EdgeKind::Imports {
                // A package without `__init__.py`: only its submodules can be imported.
                files = self.module_files(&format!("{module}/{}", r.target), ctx.lang);
            }
            if !files.is_empty() || module.starts_with('/') {
                let (mut seen, mut hits) = (HashSet::new(), BTreeSet::new());
                for &file in &files {
                    self.exposed_by(file, &r.target, r.kind, 0, &mut seen, &mut hits);
                }
                // A symbol the graph does not hold still ties the two files together.
                if hits.is_empty() && r.kind == EdgeKind::Imports {
                    hits.extend(files);
                }
                return unique(hits.into_iter());
            }
        }
        let global = |i: NodeIndex| match r.kind {
            // Without an import, a name inside a namespace is out of sight.
            EdgeKind::Calls => {
                let n = &g.graph[i];
                ctx.global && g.free.contains(&i) && (ctx.core || n.qualified_name == n.name)
            }
            EdgeKind::Imports => match g.graph[i].kind {
                NodeKind::Module => true,
                NodeKind::File => ctx.core,
                _ => false,
            },
            _ => false,
        };
        // The type is known but not where it gets this method from: as good as untyped.
        let hint = r.hint.as_deref().filter(|_| !js_typed);
        // A bare name used as a value is never a method.
        let bare_value = r.kind == EdgeKind::Uses && hint.is_none();
        let accept = |k| r.kind.accepts(k) && !(bare_value && k == NodeKind::Method);
        self.resolve(
            Query {
                target: &r.target,
                hint,
                member: r.member,
                typed: r.typed && !js_typed,
            },
            ctx,
            &accept,
            &global,
        )
    }

    /// Target of a reference that says where it lives: a file, a package laid
    /// out as directories, or the directory of the file itself. Reads only the
    /// nodes named by the reference, and never falls back to another place.
    fn placed(&self, r: &RawRef, module: &str, ctx: &FileCtx) -> Option<NodeIndex> {
        let g = self.g;
        let named =
            g.by_name(&r.target).iter().copied().filter(|&i| {
                r.kind.accepts(g.graph[i].kind) && ctx.lang.imports_from(g.lang_of(i))
            });
        let path = |i: &NodeIndex| g.graph[*i].path.as_str();
        let is_file = |i: &NodeIndex| g.graph[*i].kind == NodeKind::File;
        if let Some(spec) = module.strip_prefix(FILE) {
            let named: Vec<NodeIndex> = named
                .filter(|i| r.kind != EdgeKind::Imports || is_file(i))
                .collect();
            let at = |full: &str| {
                let hits = named.iter().filter(|i| names_file(path(i), full));
                self.pick(hits.copied())
            };
            if let Some(exact) = spec.strip_prefix('/') {
                return at(exact);
            }
            let near = join_path(ctx.path, spec).and_then(|p| at(&p));
            return near.or_else(|| {
                let hits = named.iter().filter(|i| ends_with_file(path(i), spec));
                self.pick(hits.copied())
            });
        }
        let query = g.registry.query(ctx.lang)?;
        let hits: Vec<NodeIndex> = if module == SAME_DIR {
            let top = |i: &NodeIndex| g.free.contains(i) || g.graph[*i].kind.is_type_scope();
            named
                .filter(|i| directory(path(i)) == directory(ctx.path) && top(i))
                .collect()
        } else {
            let package = module.strip_prefix(PACKAGE)?;
            named
                .filter(|i| {
                    let dir = directory(path(i));
                    if query.imports == ImportStyle::Go {
                        !dir.is_empty() && ends_with_path(package, dir)
                    } else if query.mapped_packages {
                        !dir.is_empty() && last_segment(dir) == last_segment(package)
                    } else {
                        ends_with_path(dir, package)
                    }
                })
                .collect()
        };
        // `Repo.java` and its class share a name: the class is what is imported.
        let symbols = hits.iter().copied().filter(|i| !is_file(i));
        self.pick(symbols)
            .or_else(|| self.pick(hits.iter().copied().filter(is_file)))
    }

    /// The one symbol `pool` stands for: overloads count as their first
    /// definition, a type and its own constructors as the type.
    fn pick(&self, pool: impl Iterator<Item = NodeIndex>) -> Option<NodeIndex> {
        let node = |i: NodeIndex| &self.g.graph[i];
        let mut pool: Vec<NodeIndex> = pool.collect();
        pool.sort_by(|&a, &b| node(a).id.cmp(&node(b).id));
        let types: Vec<NodeIndex> = pool
            .iter()
            .copied()
            .filter(|&i| node(i).kind.is_type_scope())
            .collect();
        let first = match types.as_slice() {
            [] => *pool.first()?,
            [one] => *one,
            _ => return None,
        };
        let main = node(first);
        let same = |i: &NodeIndex| {
            let n = node(*i);
            n.path == main.path
                && (n.qualified_name == main.qualified_name
                    || !types.is_empty() && n.qualified_name.starts_with(&main.qualified_name))
        };
        pool.iter().all(same).then_some(first)
    }

    fn choose(&self, ctx: &FileCtx, pool: impl Iterator<Item = NodeIndex>) -> Option<NodeIndex> {
        if ctx.core {
            unique(pool)
        } else {
            self.pick(pool)
        }
    }

    /// Rust only: a name found nowhere directly may come from a `pub use`.
    fn resolve_reexport(&mut self, r: &'g RawRef, ctx: &FileCtx) -> Option<NodeIndex> {
        if r.member || ctx.lang != Lang::RUST {
            return None;
        }
        let g = self.g;
        let accept = |k| r.kind.accepts(k);
        // An import says where to look; a bare call must not pick among namesakes.
        let import = r.kind == EdgeKind::Imports;
        let named = |&i: &NodeIndex| accept(g.graph[i].kind) && g.lang_of(i) == Lang::RUST;
        if ctx.local.contains_key(r.target.as_str())
            || !import && g.by_name(&r.target).iter().any(named)
        {
            return None;
        }
        let mut hits = BTreeSet::new();
        self.rust_exports(
            (&r.target, r.hint.as_deref()),
            r.kind,
            import,
            0,
            &mut HashSet::new(),
            &mut hits,
        );
        unique(hits.into_iter())
    }

    /// File nodes of a Python or JavaScript module.
    fn module_files(&self, module: &str, lang: Lang) -> Vec<NodeIndex> {
        let g = self.g;
        g.by_name(last_segment(module))
            .iter()
            .copied()
            .filter(|&i| {
                let n = &g.graph[i];
                n.kind == NodeKind::File
                    && is_module(&n.path, module)
                    && g.lang_of(i).shares_symbols_with(lang)
            })
            .collect()
    }

    /// What `target` means for a file importing it from `file`: a top-level
    /// definition, else a re-export, else a submodule.
    /// `seen` ends cycles and keeps diamonds of wildcards linear.
    fn exposed_by(
        &self,
        file: NodeIndex,
        target: &str,
        kind: EdgeKind,
        hops: usize,
        seen: &mut HashSet<(NodeIndex, String)>,
        hits: &mut BTreeSet<NodeIndex>,
    ) {
        if hops > MAX_REEXPORT_HOPS || !seen.insert((file, target.to_owned())) {
            return;
        }
        let g = self.g;
        let path = g.graph[file].path.as_str();
        // Overloads and conditional definitions are one symbol: the first id stands for it.
        let own = g
            .by_name(target)
            .iter()
            .copied()
            .filter(|&i| {
                let n = &g.graph[i];
                n.path == path && n.qualified_name == target && kind.accepts(n.kind)
            })
            .min_by(|&a, &b| g.graph[a].id.cmp(&g.graph[b].id));
        if let Some(own) = own {
            hits.insert(own);
            return;
        }
        let state = &g.files[path];
        let named = state.exports.iter().filter(|e| e.name == target);
        // `export *` leaves the default export out.
        let stars = state
            .exports
            .iter()
            .filter(|e| e.name == STAR && target != "default");
        let before = hits.len();
        for (e, wanted) in named
            .map(|e| (e, e.target.as_str()))
            .chain(stars.map(|e| (e, target)))
        {
            match &e.module {
                Some(module) => {
                    for from in self.module_files(module, state.lang) {
                        self.exposed_by(from, wanted, kind, hops + 1, seen, hits);
                    }
                }
                None if wanted != target => {
                    self.exposed_by(file, wanted, kind, hops + 1, seen, hits);
                }
                None => {}
            }
        }
        if hits.len() > before {
            return;
        }
        if state.lang == Lang::PYTHON && kind == EdgeKind::Imports {
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            if path.ends_with("__init__.py") {
                let module = if dir.is_empty() {
                    format!("/{target}")
                } else {
                    format!("/{dir}/{target}")
                };
                hits.extend(self.module_files(&module, state.lang));
            }
        }
    }

    /// Follows `pub use`: files exposing `target`, limited to those with a path
    /// segment `hint` when the reference has one.
    fn rust_exports(
        &mut self,
        (target, hint): (&'g str, Option<&'g str>),
        kind: EdgeKind,
        stars: bool,
        hops: usize,
        seen: &mut HashSet<(&'g str, Option<&'g str>)>,
        hits: &mut BTreeSet<NodeIndex>,
    ) {
        if hops > MAX_REEXPORT_HOPS || !seen.insert((target, hint)) {
            return;
        }
        let g = self.g;
        let names = [
            Some(target),
            (stars && !g.by_name(target).is_empty()).then_some(STAR),
        ];
        for name in names.into_iter().flatten() {
            for path in g.exporters.get(name).into_iter().flatten() {
                if hint.is_some_and(|h| !path.split(['/', '.']).any(|s| same_crate_name(s, h))) {
                    continue;
                }
                for e in g.files[path].exports.iter().filter(|e| e.name == name) {
                    let wanted = if name == STAR { target } else { &e.target };
                    let from = e.hint.as_deref();
                    let found: Vec<NodeIndex> = match from {
                        Some(h) => self.hinted(wanted, h),
                        None => g.by_name(wanted).to_vec(),
                    };
                    let found: Vec<NodeIndex> = found
                        .into_iter()
                        .filter(|&i| {
                            let n = &g.graph[i];
                            // `pub use a::*` exposes what `a` holds, not `a`.
                            let itself =
                                name == STAR && matches!(n.kind, NodeKind::File | NodeKind::Module);
                            kind.accepts(n.kind)
                                && n.kind != NodeKind::Method
                                && !itself
                                && g.lang_of(i) == Lang::RUST
                        })
                        .collect();
                    // Without a hint every wildcard is already visited here.
                    if found.is_empty() && (name != STAR || hint.is_some()) {
                        self.rust_exports((wanted, from), kind, stars, hops + 1, seen, hits);
                    }
                    hits.extend(found);
                }
            }
        }
    }

    /// Resolution order: a trusted qualifier (path, `self`, inferred Rust type,
    /// or a known receiver) picks among hinted candidates; otherwise the
    /// caller's file, then imported files; repo-wide unique matches only where
    /// `global` allows and never for untyped receivers. Ambiguity yields no edge,
    /// and so does a std method name on an untyped Rust receiver.
    fn resolve(
        &mut self,
        q: Query,
        ctx: &FileCtx,
        accept: &dyn Fn(NodeKind) -> bool,
        global: &dyn Fn(NodeIndex) -> bool,
    ) -> Option<NodeIndex> {
        let g = self.g;
        let Query {
            target,
            hint,
            member,
            typed,
        } = q;
        let trusted = hint.filter(|h| typed || !member || ctx.known.contains(h));
        // Rust has no `value.free_function()`. Elsewhere the receiver may be an aliased module.
        let guessed = member && trusted.is_none() && ctx.lang == Lang::RUST;
        // `Vec::len` is the std method even when a project trait gives `Vec` a `len`,
        // unless the project defines its own `Vec`.
        let std_type = ctx.lang == Lang::RUST
            && trusted.is_some_and(|h| {
                let mut own = g.by_name(h).iter();
                RUST_STD_TYPES.binary_search(&h).is_ok()
                    && !own.any(|&i| g.lang_of(i) == Lang::RUST)
            });
        if (guessed || std_type) && RUST_STD_METHODS.binary_search(&target).is_ok() {
            return None;
        }
        let unknown = member && trusted.is_none() && is_js(ctx.lang);
        if unknown && hint.is_some_and(|h| JS_GLOBALS.binary_search(&h).is_ok()) {
            return None;
        }
        // `request.headers.get()` is not the `get` of a project class, `jar.get()` may be
        // the one of `CookieJar`.
        let builtin = hint.filter(|_| unknown && JS_STD_METHODS.binary_search(&target).is_ok());
        // `f()` never names a method in Rust either.
        let bare = !member && hint.is_none() && ctx.lang == Lang::RUST;
        let ok = |i: &NodeIndex| {
            let n = &g.graph[*i];
            accept(n.kind)
                && !(guessed && n.kind == NodeKind::Function)
                && !(bare && n.kind == NodeKind::Method)
                && builtin.is_none_or(|receiver| named_after(receiver, n))
                && g.lang_of(*i).shares_symbols_with(ctx.lang)
        };
        let local: Vec<NodeIndex> = ctx
            .local
            .get(target)
            .into_iter()
            .flatten()
            .copied()
            .filter(ok)
            .collect();
        if let Some(h) = trusted {
            let hinted: Vec<NodeIndex> = self.hinted(target, h).into_iter().filter(ok).collect();
            return match hinted.as_slice() {
                [one] => Some(*one),
                _ if !ctx.core => {
                    let near = hinted.iter().copied().filter(|i| local.contains(i));
                    self.pick(near)
                        .or_else(|| self.pick(hinted.iter().copied()))
                }
                _ => unique(hinted.into_iter().filter(|i| local.contains(i))),
            };
        }
        if !local.is_empty() {
            return self.choose(ctx, local.into_iter());
        }
        let imported: Vec<NodeIndex> = self
            .in_files(target, &ctx.imported)
            .into_iter()
            .filter(ok)
            .collect();
        if !imported.is_empty() {
            return self.choose(ctx, imported.into_iter());
        }
        if member {
            return None;
        }
        let everywhere = g.by_name(target).iter().copied();
        self.choose(ctx, everywhere.filter(|i| ok(i) && global(*i)))
    }

    fn index(&mut self, target: &str) -> Option<&NameIndex> {
        let g = self.g;
        let all = g.by_name(target);
        if all.len() < NAME_INDEX_MIN {
            return None;
        }
        Some(self.name_index.entry(target.to_owned()).or_insert_with(|| {
            let mut index = NameIndex::default();
            for &i in all {
                let n = &g.graph[i];
                let mut segs: Vec<&str> = segments(n).collect();
                segs.sort_unstable();
                segs.dedup();
                for s in segs {
                    index.by_segment.entry(s.to_owned()).or_default().push(i);
                }
                index.by_path.entry(n.path.clone()).or_default().push(i);
            }
            index
        }))
    }

    fn hinted(&mut self, target: &str, hint: &str) -> Vec<NodeIndex> {
        let g = self.g;
        match self.index(target) {
            Some(index) => index.by_segment.get(hint).cloned().unwrap_or_default(),
            None => g
                .by_name(target)
                .iter()
                .copied()
                .filter(|&i| segments(&g.graph[i]).any(|s| s == hint))
                .collect(),
        }
    }

    fn in_files(&mut self, target: &str, paths: &BTreeSet<&str>) -> Vec<NodeIndex> {
        let g = self.g;
        match self.index(target) {
            Some(index) => paths
                .iter()
                .filter_map(|p| index.by_path.get(*p))
                .flatten()
                .copied()
                .collect(),
            None => g
                .by_name(target)
                .iter()
                .copied()
                .filter(|&i| paths.contains(g.graph[i].path.as_str()))
                .collect(),
        }
    }
}

fn unique(mut pool: impl Iterator<Item = NodeIndex>) -> Option<NodeIndex> {
    let first = pool.next()?;
    pool.next().is_none().then_some(first)
}

fn is_type_like(kind: NodeKind) -> bool {
    kind.is_type_scope() || kind == NodeKind::Type
}

/// Whether the type owning `member` is named after the last word of `receiver`.
fn named_after(receiver: &str, member: &Node) -> bool {
    let start = receiver.rfind(|c: char| c.is_ascii_uppercase());
    let word = receiver[start.unwrap_or(0)..].to_ascii_lowercase();
    // `orders.get()` may be the one of `OrderClient`.
    let word = word.strip_suffix('s').unwrap_or(&word);
    let owner = member.qualified_name.strip_suffix(&member.name);
    word.len() > 2 && owner.is_some_and(|o| o.to_ascii_lowercase().contains(word))
}

fn is_js(lang: Lang) -> bool {
    matches!(lang, Lang::JAVASCRIPT | Lang::TYPESCRIPT | Lang::TSX)
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Whether `path` is `tail` or ends with it at a segment boundary.
fn ends_with_path(path: &str, tail: &str) -> bool {
    path.strip_suffix(tail)
        .is_some_and(|head| head.is_empty() || head.ends_with('/'))
}

/// Whether `spec` names the file `path`, with or without its extension.
fn names_file(path: &str, spec: &str) -> bool {
    path == spec || path.rsplit_once('.').is_some_and(|(stem, _)| stem == spec)
}

fn ends_with_file(path: &str, spec: &str) -> bool {
    ends_with_path(path, spec)
        || path
            .rsplit_once('.')
            .is_some_and(|(stem, _)| ends_with_path(stem, spec))
}

/// Cargo turns the dashes of a crate directory into underscores.
fn same_crate_name(segment: &str, name: &str) -> bool {
    segment.len() == name.len()
        && segment
            .bytes()
            .zip(name.bytes())
            .all(|(a, b)| a == b || (a == b'-' && b == b'_'))
}

fn segments(n: &Node) -> impl Iterator<Item = &str> {
    n.qualified_name
        .split([':', '.'])
        .chain(n.path.split(['/', '.']))
}

#[cfg(test)]
mod tests {
    use petgraph::visit::{EdgeRef, IntoEdgeReferences};

    use super::*;
    use crate::extract::extract;
    use crate::lang::Lang;

    fn build(files: &[(&str, &str)]) -> CodeGraph {
        let facts: Vec<FileFacts> = files
            .iter()
            .map(|(p, s)| extract(p, Lang::from_path(p.as_ref()).unwrap(), s).unwrap())
            .collect();
        CodeGraph::build(&facts)
    }

    fn edges(g: &CodeGraph, kind: EdgeKind) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = g
            .graph()
            .edge_references()
            .filter(|e| *e.weight() == kind)
            .map(|e| {
                (
                    g.graph()[e.source()].id.clone(),
                    g.graph()[e.target()].id.clone(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_owned(), b.to_owned())
    }

    #[test]
    fn resolves_cross_file_calls_and_imports() {
        let g = build(&[
            ("a.py", "def helper():\n    pass\n"),
            ("b.py", "from a import helper\ndef run():\n    helper()\n"),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("b.py#run", "a.py#helper")]
        );
        assert_eq!(edges(&g, EdgeKind::Imports), [pair("b.py", "a.py#helper")]);
        assert_eq!(
            edges(&g, EdgeKind::Contains),
            [pair("a.py", "a.py#helper"), pair("b.py", "b.py#run")]
        );
    }

    #[test]
    fn hint_disambiguates_same_name() {
        let g = build(&[(
            "x.rs",
            "struct A; impl A { fn new() {} }\nstruct B; impl B { fn new() {} }\nfn main() { A::new(); }",
        )]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("x.rs#main", "x.rs#A::new")]
        );
    }

    #[test]
    fn ambiguous_names_produce_no_edge() {
        let g = build(&[
            ("a.py", "def util(): pass\n"),
            ("b.py", "def util(): pass\n"),
            ("c.py", "def run():\n    util()\n"),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn unique_free_function_resolves_repo_wide() {
        let g = build(&[
            ("a.py", "def util(): pass\n"),
            ("c.py", "def run():\n    util()\n"),
        ]);
        assert_eq!(edges(&g, EdgeKind::Calls), [pair("c.py#run", "a.py#util")]);
    }

    #[test]
    fn same_file_wins_over_other_files() {
        let g = build(&[
            ("a.py", "def util(): pass\n"),
            ("b.py", "def util(): pass\ndef run():\n    util()\n"),
        ]);
        assert_eq!(edges(&g, EdgeKind::Calls), [pair("b.py#run", "b.py#util")]);
    }

    #[test]
    fn member_of_known_module_is_not_guessed() {
        let g = build(&[
            ("a.py", "def join(): pass\n"),
            ("b.py", "def other(): pass\n"),
            ("c.py", "import b\ndef run():\n    b.join()\n"),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn test_no_false_positive_method_call() {
        let g = build(&[
            (
                "src/other.rs",
                "pub struct OtherStruct; impl OtherStruct { pub fn save(&self) {} }",
            ),
            ("src/main.rs", "fn run(x: Thing) { x.save(); }"),
            ("app.py", "def run(user):\n    user.save()\n"),
            (
                "models.py",
                "class OtherStruct:\n    def save(self):\n        pass\n",
            ),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn untyped_receiver_resolves_in_imported_module() {
        let g = build(&[
            (
                "models.py",
                "class User:\n    def save(self):\n        pass\n",
            ),
            (
                "app.py",
                "from models import User\ndef run(u):\n    u.save()\n",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("app.py#run", "models.py#User.save")]
        );
    }

    #[test]
    fn self_receiver_resolves_to_own_method() {
        let g = build(&[(
            "a.rs",
            "struct A; impl A { fn go(&self) { self.step(); } fn step(&self) {} }\n\
             struct B; impl B { fn step(&self) {} }",
        )]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("a.rs#A::go", "a.rs#A::step")]
        );
    }

    #[test]
    fn std_method_names_are_not_guessed() {
        let g = build(&[
            (
                "a.rs",
                "pub struct A; impl Clone for A { fn clone(&self) -> A { A } }\n\
                 impl A { pub fn len(&self) -> usize { 0 } pub fn save(&self) {} }\n\
                 fn decode() { fn gather() {} gather(); }",
            ),
            (
                "b.rs",
                "use crate::a::A;\nfn run() { let x = A; x.clone(); x.items.len(); x.gather(); x.save(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("a.rs#decode", "a.rs#decode::gather"),
                pair("b.rs#run", "a.rs#A::save"),
            ]
        );
    }

    #[test]
    fn self_len_still_resolves() {
        let g = build(&[(
            "a.rs",
            "struct A; impl A { fn len(&self) -> usize { 0 } fn go(&self) { self.len(); A::len(self); } }",
        )]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("a.rs#A::go", "a.rs#A::len")]
        );
    }

    #[test]
    fn rust_aliases_and_reexports_resolve() {
        let g = build(&[
            (
                "my-lib/src/lib.rs",
                "mod imp;\npub use imp::real_fn as public_fn;\npub use imp::Engine;\npub use imp::*;",
            ),
            (
                "my-lib/src/imp.rs",
                "pub fn real_fn() {}\npub struct Engine; impl Engine { pub fn new() {} }\npub struct Star;",
            ),
            (
                "app/src/main.rs",
                "use my_lib::{public_fn, Star};\nuse my_lib::Engine as Eng;\n\
                 use my_lib::imp::{self, real_fn as rf};\n\
                 fn a() { public_fn(); }\nfn b() { rf(); }\nfn c() { Eng::new(); }",
            ),
        ]);
        let imp = |s: &str| format!("my-lib/src/imp.rs{s}");
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("app/src/main.rs#a", &imp("#real_fn")),
                pair("app/src/main.rs#b", &imp("#real_fn")),
                pair("app/src/main.rs#c", &imp("#Engine::new")),
            ]
        );
        let imports: Vec<String> = edges(&g, EdgeKind::Imports)
            .into_iter()
            .filter(|(from, _)| from.starts_with("app"))
            .map(|(_, to)| to)
            .collect();
        assert_eq!(
            imports,
            [imp(""), imp("#Engine"), imp("#Star"), imp("#real_fn")]
        );
    }

    #[test]
    fn rust_wildcard_does_not_expose_its_own_module() {
        let g = build(&[
            ("src/cuda/mod.rs", "mod graph;\npub use graph::*;"),
            ("src/cuda/graph.rs", "pub fn a() {}"),
            ("src/draft/mod.rs", "mod graph;\nuse graph::*;"),
            ("src/draft/graph.rs", "pub fn b() {}"),
        ]);
        let wrong = pair("src/draft/mod.rs", "src/cuda/graph.rs");
        assert!(!edges(&g, EdgeKind::Imports).contains(&wrong));
    }

    #[test]
    fn rust_wildcard_of_an_external_module_has_no_target() {
        let g = build(&[
            ("src/core.rs", "pub fn a() {}"),
            ("src/x.rs", "use dep::core::*;"),
            ("src/y.rs", "use crate::core::*;"),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Imports),
            [pair("src/y.rs", "src/core.rs")]
        );
    }

    #[test]
    fn rust_reexports_do_not_widen_receiver_guesses() {
        let g = build(&[
            ("my-lib/src/lib.rs", "mod imp;\npub use imp::Builder;"),
            (
                "my-lib/src/imp.rs",
                "pub struct Builder; impl Builder { pub fn dtype(&self) {} }",
            ),
            (
                "app/src/main.rs",
                "use my_lib::Builder;\nfn a(_: Builder, t: Tensor) { t.dtype(); }",
            ),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn typescript_modules_resolve_by_path() {
        let g = build(&[
            (
                "a/util.ts",
                "export function fmt() {}\nfunction main() {}\nexport default main;",
            ),
            ("b/util.ts", "export function fmt() {}"),
            (
                "a/index.ts",
                "export * from './util';\nexport { fmt as format, default as run } from './util';\nexport * as all from './util';",
            ),
            (
                "a/use.ts",
                "import { fmt } from './util';\nimport { fmt as f2 } from '../b/util.js';\n\
                 import { format, run } from '.';\nimport { fmt as f3 } from '@/a';\n\
                 import go from './util';\nimport * as U from '../b/util';\n\
                 function c1() { fmt(); }\nfunction c2() { f2(); }\nfunction c3() { format(); }\n\
                 function c4() { run(); }\nfunction c5() { f3(); }\nfunction c6() { go(); }\n\
                 function c7() { U.fmt(); }\nfunction c8() { missing(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("a/use.ts#c1", "a/util.ts#fmt"),
                pair("a/use.ts#c2", "b/util.ts#fmt"),
                pair("a/use.ts#c3", "a/util.ts#fmt"),
                pair("a/use.ts#c4", "a/util.ts#main"),
                pair("a/use.ts#c5", "a/util.ts#fmt"),
                pair("a/use.ts#c6", "a/util.ts#main"),
                pair("a/use.ts#c7", "b/util.ts#fmt"),
            ]
        );
    }

    #[test]
    fn python_modules_resolve_by_path() {
        let g = build(&[
            ("pkg/__init__.py", "from .util import helper\n"),
            ("pkg/util.py", "def helper(): pass\ndef other(): pass\n"),
            ("alt/util.py", "def helper(): pass\n"),
            (
                "main.py",
                "from pkg.util import helper as h\nfrom pkg import helper\nimport pkg.util as u\n\
                 from pkg import util\n\
                 def a(): h()\ndef b(): helper()\ndef c(): u.other()\ndef d(): util.other()\n",
            ),
            ("alt/zed.py", "from . import util\ndef z(): util.helper()\n"),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("alt/zed.py#z", "alt/util.py#helper"),
                pair("main.py#a", "pkg/util.py#helper"),
                pair("main.py#b", "pkg/util.py#helper"),
                pair("main.py#c", "pkg/util.py#other"),
                pair("main.py#d", "pkg/util.py#other"),
            ]
        );
    }

    #[test]
    fn export_cycles_end() {
        let g = build(&[
            (
                "a.ts",
                "export * from './b';\nexport { x as x } from './b';",
            ),
            ("b.ts", "export * from './a';"),
            ("c.ts", "import { x } from './a';\nfunction f() { x(); }"),
            ("l.rs", "pub use m::y;"),
            ("m.rs", "pub use l::y;"),
            ("n.rs", "use l::y;\nfn f() { y(); }"),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn constants_macros_and_values_resolve() {
        let g = build(&[
            (
                "src/a.rs",
                "pub const LIMIT: u8 = 1;\npub fn load() {}\n\
                 macro_rules! m { () => {} }\npub fn m() {}",
            ),
            (
                "src/b.rs",
                "use crate::a::{load as ld, LIMIT};\n\
                 fn f() { each(ld); g(LIMIT); m!(); }\nfn h(ld: u8) { each(ld); }",
            ),
            (
                "ui.tsx",
                "export const Card = memo(() => 1);\nclass K { go() {} }\nexport function go() {}",
            ),
            (
                "page.tsx",
                "import { Card, go } from './ui';\nfunction P() { return <Card onClick={go} />; }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Uses),
            [
                pair("page.tsx#P", "ui.tsx#go"),
                pair("src/b.rs#f", "src/a.rs#LIMIT"),
                pair("src/b.rs#f", "src/a.rs#load"),
            ]
        );
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("page.tsx#P", "ui.tsx#Card"),
                pair("src/b.rs#f", "src/a.rs#m!"),
            ]
        );
    }

    #[test]
    fn constant_receivers_are_untyped_unless_they_hold_methods() {
        let g = build(&[
            (
                "src/t.rs",
                "pub struct Table; impl Table { pub fn tune(&self) {} }",
            ),
            (
                "src/u.rs",
                "use crate::t::Table;\nstatic TUNED: Table = Table;\nfn f() { TUNED.tune(); }",
            ),
            (
                "o.ts",
                "const api = { load() {} };\nfunction load() {}\nfunction f() { api.load(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("o.ts#f", "o.ts#api.load"),
                pair("src/u.rs#f", "src/t.rs#Table::tune"),
            ]
        );
    }

    #[test]
    fn std_methods_are_not_project_methods() {
        let g = build(&[
            (
                "src/rows.rs",
                "pub struct Own; impl Own { pub fn len(&self) {} }\n\
                 impl Rows for Vec<u8> { fn len(&self) {} fn rows(&self) {} }\n\
                 impl TryFrom<Own> for dep::DType { fn try_from(o: Own) {} }",
            ),
            (
                "src/use.rs",
                "use crate::rows::Own;\n\
                 fn f() { a(Vec::len); a(Vec::rows); a(Own::len); Vec::len(x); DType::try_from(o); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Uses),
            [
                pair("src/use.rs#f", "src/rows.rs#Own::len"),
                pair("src/use.rs#f", "src/rows.rs#Vec::rows"),
            ]
        );
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("src/use.rs#f", "src/rows.rs#DType::try_from")]
        );
    }

    #[test]
    fn calls_stay_within_one_language() {
        let g = build(&[
            ("a.rs", "pub fn len() {}\npub fn boot() {}"),
            ("b.py", "def run(x):\n    len(x)\n"),
            ("c.ts", "export function go() { boot(); draw(); }"),
            ("d.jsx", "export function draw() {}"),
        ]);
        assert_eq!(edges(&g, EdgeKind::Calls), [pair("c.ts#go", "d.jsx#draw")]);
    }

    #[test]
    fn bare_rust_call_never_targets_a_method() {
        let g = build(&[(
            "a.rs",
            "struct A; impl Drop for A { fn drop(&mut self) {} }\nfn run(a: A) { drop(a); }",
        )]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn std_method_list_is_sorted() {
        assert!(RUST_STD_METHODS.is_sorted());
        assert!(RUST_STD_TYPES.is_sorted());
        assert!(JS_STD_METHODS.is_sorted());
        assert!(JS_GLOBALS.is_sorted());
    }

    #[test]
    fn implements_across_files() {
        let g = build(&[
            ("t.rs", "pub trait Tr { fn go(&self); }"),
            (
                "s.rs",
                "struct S; impl crate::t::Tr for S { fn go(&self) {} }",
            ),
            (
                "o.rs",
                "use crate::t::Tr;\nuse crate::s::S;\nimpl Tr for S {}",
            ),
        ]);
        assert_eq!(edges(&g, EdgeKind::Implements), [pair("s.rs#S", "t.rs#Tr")]);
    }

    #[test]
    fn typed_rust_receivers_resolve_strictly() {
        let g = build(&[
            (
                "src/a.rs",
                "pub struct Tensor;\nimpl Tensor { pub fn new() -> Self { Tensor } pub fn save(&self) {} }\n\
                 pub struct Other;\nimpl Other { pub fn save(&self) {} }\n\
                 pub struct Holder { pub tensor: Tensor }\n\
                 impl Holder { pub fn run(&self) { self.tensor.save(); } }",
            ),
            (
                "src/b.rs",
                "use crate::a::Tensor;\nuse crate::a::Tensor as T;\n\
                 fn param(x: Tensor) { x.save(); }\n\
                 fn annotated() { let x: Tensor = Tensor::new(); x.save(); }\n\
                 fn constructed() { let x = Tensor::new(); x.save(); }\n\
                 fn aliased(x: T) { x.save(); }\n\
                 fn unknown(x: Missing) { x.save(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("src/a.rs#Holder::run", "src/a.rs#Tensor::save"),
                pair("src/b.rs#aliased", "src/a.rs#Tensor::save"),
                pair("src/b.rs#annotated", "src/a.rs#Tensor::new"),
                pair("src/b.rs#annotated", "src/a.rs#Tensor::save"),
                pair("src/b.rs#constructed", "src/a.rs#Tensor::new"),
                pair("src/b.rs#constructed", "src/a.rs#Tensor::save"),
                pair("src/b.rs#param", "src/a.rs#Tensor::save"),
            ]
        );
    }

    #[test]
    fn typed_javascript_fields_resolve_to_their_class() {
        let g = build(&[
            (
                "src/db.ts",
                "export class Base { close() {} }\n\
                 export class Db extends Base { get() {} }\n\
                 export class Cache { get() {} }\n\
                 export default class { ping() {} }",
            ),
            (
                "src/store.ts",
                "import Pinger, { Db as Database } from './db';\n\
                 import { Remote } from 'remote';\n\
                 interface Log { info(): void }\n\
                 class Store {\n\
                   private db: Database; log?: Log; pinger = new Pinger(); far: Remote; seen = new Map();\n\
                   get() { this.db.get(); }\n\
                   end() { this.db.close(); this.log?.info(); this.pinger.ping(); }\n\
                   none() { this.far.get(); this.seen.get(); }\n\
                 }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("src/store.ts#Store", "src/db.ts#default"),
                pair("src/store.ts#Store.end", "src/db.ts#Base.close"),
                pair("src/store.ts#Store.end", "src/db.ts#default.ping"),
                pair("src/store.ts#Store.end", "src/store.ts#Log.info"),
                pair("src/store.ts#Store.get", "src/db.ts#Db.get"),
            ]
        );
    }

    #[test]
    fn javascript_aliases_chains_and_inheritance_resolve() {
        let g = build(&[
            (
                "src/sdk.ts",
                "export class Volumes { open() {} }\n\
                 export class Platinum { volumes = new Volumes(); ping() {} }\n\
                 export type Alias = Platinum;",
            ),
            (
                "src/app.ts",
                "import { Alias, Platinum } from './sdk';\n\
                 type Client = Platinum;\n\
                 type Remote = Alias;\n\
                 class Base { close() {} }\n\
                 class Store extends Base {\n\
                   private client: Client;\n\
                   run() {\n\
                     const pt = new Platinum();\n\
                     const remote: Remote = pt;\n\
                     pt.ping();\n\
                     remote.ping();\n\
                     this.client.volumes.open();\n\
                     this.close();\n\
                   }\n\
                 }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("src/app.ts#Store.run", "src/app.ts#Base.close"),
                pair("src/app.ts#Store.run", "src/sdk.ts#Platinum"),
                pair("src/app.ts#Store.run", "src/sdk.ts#Platinum.ping"),
                pair("src/app.ts#Store.run", "src/sdk.ts#Volumes.open"),
                pair("src/sdk.ts#Platinum", "src/sdk.ts#Volumes"),
            ]
        );
    }

    #[test]
    fn typescript_factory_return_types_resolve_to_their_functions() {
        let g = build(&[
            (
                "seam.ts",
                "export function createSeam() {\n  async function getMe() {}\n  return { getMe };\n}\n\
                 export type Seam = ReturnType<typeof createSeam>;\n\
                 export type Headers = { read(name: string): string };\n\
                 export interface Client { api: { orders: { fetch(): void } } }\n\
                 export interface Runs { run(): void }\n\
                 export interface Schema<I extends Runs = Runs> { internals: I }",
            ),
            (
                "runtime.ts",
                "import type { Seam } from './seam';\nexport interface Runtime { portal: Seam }",
            ),
            (
                "route.ts",
                "import type { Runtime } from './runtime';\nimport type { Client, Headers, Schema } from './seam';\n\
                 function fetch(c: Client) { c.api.orders.fetch(); }\n\
                 async function route(rt: Runtime) { await rt.portal.getMe(); }\n\
                 function host(h: Headers) { h.read('host'); }\n\
                 function parse(s: Schema) { s.internals.run(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("route.ts#fetch", "seam.ts#Client.fetch"),
                pair("route.ts#host", "seam.ts#Headers.read"),
                pair("route.ts#parse", "seam.ts#Runs.run"),
                pair("route.ts#route", "seam.ts#createSeam.getMe"),
            ]
        );
    }

    #[test]
    fn javascript_builtins_are_not_linked_to_project_namesakes() {
        let g = build(&[
            (
                "cache.ts",
                "export interface Cache { get(key: string): string; load(): void }\n\
                 export function all() {}\nexport function parse() {}",
            ),
            (
                "route.ts",
                "import { all, parse, type Cache } from './cache';\n\
                 function route(request) {\n  request.headers.get('host');\n  \
                 new URL('/').searchParams.get('q');\n  Promise.all([]);\n  Date.parse('');\n}\n\
                 function typed(cache: Cache) { cache.get('k'); }\n\
                 function guessed(it) { it.load(); }\n\
                 function named(cache) { cache.get('k'); }\n\
                 function native(s: string) { s.parse(); [1].parse(); new Map().parse(); }\n\
                 function cast(x) { (x as Cache).load(); }",
            ),
            (
                "actions.ts",
                "export function actions(portal) {\n  return { logout() { return portal.logout(); } };\n}\n\
                 export class Tree { walk(node: Tree) { node.walk(node); } }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("actions.ts#Tree.walk", "actions.ts#Tree.walk"),
                pair("route.ts#cast", "cache.ts#Cache.load"),
                pair("route.ts#guessed", "cache.ts#Cache.load"),
                pair("route.ts#named", "cache.ts#Cache.get"),
                pair("route.ts#typed", "cache.ts#Cache.get"),
            ]
        );
    }

    #[test]
    fn typescript_interface_fields_and_utility_types_resolve() {
        let g = build(&[
            (
                "src/format.ts",
                "export interface Clock { label(): string }\n\
                 export interface Other { label(): string }\n\
                 export interface Format { clock: Clock; nested: { inner: Other } }",
            ),
            (
                "src/app.ts",
                "import { Clock, Format } from './format';\n\
                 function chain(format: Format) { format.clock.label(); }\n\
                 function picked(clock: Pick<Clock, 'label'>) { clock.label(); }\n\
                 function readonly(format: Readonly<Format>) { format.clock.label(); }\n\
                 function nested(format: Format) { format.inner.label(); }",
            ),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [
                pair("src/app.ts#chain", "src/format.ts#Clock.label"),
                pair("src/app.ts#picked", "src/format.ts#Clock.label"),
                pair("src/app.ts#readonly", "src/format.ts#Clock.label"),
            ]
        );
    }

    #[test]
    fn javascript_unresolved_aliases_and_chains_stay_out() {
        let g = build(&[
            ("src/sdk.ts", "export class Platinum { ping() {} }"),
            (
                "src/app.ts",
                "import { Platinum } from './sdk';\n\
                 type Missing = Unknown;\n\
                 class Store {\n\
                   private client: Missing;\n\
                   run() {\n\
                     const made = new Missing();\n\
                     made.ping();\n\
                     this.client.ping();\n\
                     this.client.volumes.open();\n\
                   }\n\
                 }",
            ),
        ]);
        let calls: Vec<_> = edges(&g, EdgeKind::Calls)
            .into_iter()
            .filter(|(from, _)| from.ends_with("#Store.run"))
            .collect();
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn build_ignores_input_order() {
        let a = (
            "a.ts",
            "import { b } from './b';\nexport function a() { b(); }",
        );
        let b = ("b.ts", "export function b() { a(); }\nclass C extends D {}");
        let dump = |g: &CodeGraph| {
            let mut nodes: Vec<Node> = g.graph().node_weights().cloned().collect();
            nodes.sort_by(|x, y| x.id.cmp(&y.id));
            (
                nodes,
                edges(g, EdgeKind::Calls),
                edges(g, EdgeKind::Imports),
            )
        };
        assert_eq!(dump(&build(&[a, b])), dump(&build(&[b, a])));
    }
}
