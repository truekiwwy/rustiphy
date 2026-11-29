//! Code graph with incremental, per-file updates.
//!
//! Invariant: resolving a file's refs reads only the file's own nodes and the
//! nodes named by its refs (targets, hints, impl types). So when a file
//! changes, only files whose refs mention an added, removed or re-kinded name
//! (`referrers`) need re-resolution, and the result equals a cold build.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;

use petgraph::stable_graph::{EdgeIndex, NodeIndex, StableDiGraph};

use crate::error::CoreError;
use crate::extract::{FileFacts, RawRef, RefSource, extract, hash};
use crate::lang::Lang;
use crate::model::{EdgeKind, Node, NodeKind};
use crate::{community, scan};

/// Edge identity inside one in-memory graph.
pub type EdgeKey = (NodeIndex, NodeIndex, EdgeKind);
/// Edge identity by stable node ids: `(source, kind, target)`.
pub type EdgeId = (String, EdgeKind, String);

/// Names with at least this many candidates get a lazily built index.
const NAME_INDEX_MIN: usize = 32;

#[derive(Debug, Clone)]
pub(crate) struct FileState {
    pub(crate) lang: Lang,
    /// File node first, then symbols in extraction order.
    pub(crate) nodes: Vec<NodeIndex>,
    pub(crate) contains: Vec<(usize, usize)>,
    pub(crate) refs: Vec<RawRef>,
    /// Edges resolved from this file's contains pairs and refs.
    pub(crate) produced: BTreeSet<EdgeKey>,
}

/// Candidates of one frequent name, split by path segment and by file.
#[derive(Debug, Default)]
struct NameIndex {
    by_segment: HashMap<String, Vec<NodeIndex>>,
    by_path: HashMap<String, Vec<NodeIndex>>,
}

#[derive(Debug, Default)]
pub struct CodeGraph {
    graph: StableDiGraph<Node, EdgeKind>,
    /// Ordered, so community detection gets a canonical node order for free.
    ids: BTreeMap<String, NodeIndex>,
    names: HashMap<String, Vec<NodeIndex>>,
    /// `Function` nodes directly under a file or module.
    free: HashSet<NodeIndex>,
    pub(crate) files: BTreeMap<String, FileState>,
    /// Name -> files whose refs mention it as target, hint or impl type.
    referrers: HashMap<String, BTreeSet<String>>,
    /// Edge -> graph index and number of files producing it.
    edges: HashMap<EdgeKey, (EdgeIndex, u32)>,
    communities: HashMap<NodeIndex, u32>,
    name_index: HashMap<String, NameIndex>,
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
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Delta {
    /// File records to rewrite, or to delete when the file left the graph.
    pub files: BTreeSet<String>,
    /// Node ids to upsert.
    pub nodes: BTreeSet<String>,
    pub removed_nodes: BTreeSet<String>,
    pub added_edges: BTreeSet<EdgeId>,
    pub removed_edges: BTreeSet<EdgeId>,
}

impl CodeGraph {
    /// Builds the graph from extracted files. The result depends only on the
    /// set of files, not on their order or on update history.
    pub fn build(files: &[FileFacts]) -> Self {
        let mut g = Self::default();
        for f in files {
            g.register(f.clone());
        }
        let paths: Vec<String> = g.files.keys().cloned().collect();
        for p in paths {
            let set = g.produce(&p);
            for &e in &set {
                g.inc(e);
            }
            g.state_mut(&p).produced = set;
        }
        g.communities = community::detect(&g);
        g
    }

    /// Rebuilds a graph from persisted parts without resolving anything.
    pub(crate) fn restore(
        files: Vec<(FileFacts, Vec<EdgeId>)>,
        communities: &HashMap<String, u32>,
    ) -> Self {
        let mut g = Self::default();
        let mut pending = Vec::with_capacity(files.len());
        for (f, edges) in files {
            pending.push((f.path.clone(), edges));
            g.register(f);
        }
        for (path, edges) in pending {
            let set: BTreeSet<EdgeKey> = edges
                .iter()
                .filter_map(|(a, k, b)| Some((g.index_of(a)?, g.index_of(b)?, *k)))
                .collect();
            for &e in &set {
                g.inc(e);
            }
            g.state_mut(&path).produced = set;
        }
        g.communities = g
            .graph
            .node_indices()
            .filter_map(|i| Some((i, *communities.get(&g.graph[i].id)?)))
            .collect();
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

    pub fn has_file(&self, rel: &str) -> bool {
        self.files.contains_key(rel)
    }

    pub fn edge_id(&self, e: EdgeKey) -> EdgeId {
        (self.graph[e.0].id.clone(), e.2, self.graph[e.1].id.clone())
    }

    /// Brings `rel` in line with the file on disk under `root`: re-extracts it
    /// if its content hash changed, removes it if it is gone, excluded,
    /// ignored or too large. Other files are never parsed.
    pub fn update_file(&mut self, root: &Path, rel: &str) -> Result<UpdateStats, CoreError> {
        let abs = root.join(rel);
        let Some(lang) = Lang::from_path(Path::new(rel)) else {
            return Ok(self.remove_file(rel));
        };
        let known = self.files.contains_key(rel);
        if scan::is_excluded(rel) || !abs.is_file() || (!known && !scan::is_indexable(root, rel)) {
            return Ok(self.remove_file(rel));
        }
        let src = match scan::read_source(&abs) {
            Ok(src) => src,
            Err(CoreError::TooLarge { .. }) => return Ok(self.remove_file(rel)),
            Err(CoreError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                return Ok(self.remove_file(rel));
            }
            Err(e) => return Err(e),
        };
        if known && self.graph[self.files[rel].nodes[0]].hash == hash(&src) {
            return Ok(UpdateStats::default());
        }
        let facts = extract(rel, lang, &src).ok_or(CoreError::Parse { path: abs })?;
        Ok(self.replace(rel, Some(facts)))
    }

    /// Drops every node of `rel` and the edges touching them.
    pub fn remove_file(&mut self, rel: &str) -> UpdateStats {
        if self.files.contains_key(rel) {
            self.replace(rel, None)
        } else {
            UpdateStats::default()
        }
    }

    fn state_mut(&mut self, path: &str) -> &mut FileState {
        self.files.get_mut(path).expect("file is registered")
    }

    fn insert(&mut self, node: Node) -> NodeIndex {
        let (id, name) = (node.id.clone(), node.name.clone());
        let ix = self.graph.add_node(node);
        self.ids.insert(id, ix);
        self.names.entry(name).or_default().push(ix);
        ix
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
        let free = free_flags(&f);
        let nodes = f
            .nodes
            .into_iter()
            .zip(free)
            .map(|(n, is_free)| {
                let ix = self.insert(n);
                if is_free {
                    self.free.insert(ix);
                }
                ix
            })
            .collect();
        self.add_referrers(&f.path, &f.refs);
        self.files.insert(
            f.path,
            FileState {
                lang: f.lang,
                nodes,
                contains: f.contains,
                refs: f.refs,
                produced: BTreeSet::new(),
            },
        );
    }

    fn add_referrers(&mut self, path: &str, refs: &[RawRef]) {
        for name in refs.iter().flat_map(ref_names) {
            self.referrers
                .entry(name.to_owned())
                .or_default()
                .insert(path.to_owned());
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
        let id = self.edge_id(e);
        if self.dec(e) {
            st.edges_removed += 1;
            st.delta.removed_edges.insert(id);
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
        let affected: BTreeSet<String> = old_sigs
            .symmetric_difference(&new_sigs)
            .map(|s| s.2.clone())
            .collect();
        let redo: BTreeSet<String> = affected
            .iter()
            .filter_map(|n| self.referrers.get(n))
            .flatten()
            .filter(|p| p.as_str() != path && self.files.contains_key(p.as_str()))
            .cloned()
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
        }
        match new {
            Some(f) => {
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
                            self.insert(n)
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
                self.files.insert(
                    path.to_owned(),
                    FileState {
                        lang: f.lang,
                        nodes,
                        contains: f.contains,
                        refs: f.refs,
                        produced,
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
                    st.delta.added_edges.insert(self.edge_id(e));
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

        if st.nodes_added + st.nodes_removed + st.edges_added + st.edges_removed > 0 {
            let fresh = community::detect(self);
            for (ix, c) in &fresh {
                if self.communities.get(ix) != Some(c) {
                    st.delta.nodes.insert(self.graph[*ix].id.clone());
                }
            }
            self.communities = fresh;
            st.communities_recomputed = true;
        }
        st
    }
}

fn ref_names(r: &RawRef) -> impl Iterator<Item = &str> {
    let named = match &r.source {
        RefSource::Named(ty) => Some(ty.as_str()),
        RefSource::Local(_) => None,
    };
    [Some(r.target.as_str()), r.hint.as_deref(), named]
        .into_iter()
        .flatten()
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
            n.kind == NodeKind::Function
                && p.is_some_and(|p| matches!(f.nodes[p].kind, NodeKind::File | NodeKind::Module))
        })
        .collect()
}

/// What one file can see while resolving its refs.
struct FileCtx<'g> {
    local: HashMap<&'g str, Vec<NodeIndex>>,
    /// Local names plus imported names and modules: receivers named after
    /// these are types or modules, not untyped locals.
    known: HashSet<&'g str>,
    imported: BTreeSet<&'g str>,
}

struct Resolver<'g, 'c> {
    g: &'g CodeGraph,
    name_index: &'c mut HashMap<String, NameIndex>,
}

impl<'g> Resolver<'g, '_> {
    fn file(&mut self, path: &str) -> BTreeSet<EdgeKey> {
        let g = self.g;
        let state = &g.files[path];
        let mut out: BTreeSet<EdgeKey> = state
            .contains
            .iter()
            .map(|&(p, c)| (state.nodes[p], state.nodes[c], EdgeKind::Contains))
            .collect();
        let mut ctx = FileCtx {
            local: HashMap::new(),
            known: HashSet::new(),
            imported: BTreeSet::new(),
        };
        for &ix in &state.nodes {
            let name = g.graph[ix].name.as_str();
            ctx.local.entry(name).or_default().push(ix);
            ctx.known.insert(name);
        }
        let (imports, others): (Vec<&RawRef>, Vec<&RawRef>) =
            state.refs.iter().partition(|r| r.kind == EdgeKind::Imports);
        for r in &imports {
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
        let resolved: Vec<(&RawRef, NodeIndex)> = imports
            .into_iter()
            .filter_map(|r| Some((r, self.resolve_ref(r, &ctx)?)))
            .collect();
        for &(_, to) in &resolved {
            ctx.imported.insert(g.graph[to].path.as_str());
        }
        let resolved = resolved.into_iter().chain(
            others
                .into_iter()
                .filter_map(|r| Some((r, self.resolve_ref(r, &ctx)?)))
                .collect::<Vec<_>>(),
        );
        for (r, to) in resolved {
            let from = match &r.source {
                RefSource::Local(i) => Some(state.nodes[*i]),
                RefSource::Named(ty) => {
                    self.resolve(ty, None, false, &ctx, &NodeKind::is_type_scope, &|_| false)
                }
            };
            if let Some(from) = from {
                out.insert((from, to, r.kind));
            }
        }
        out
    }

    fn resolve_ref(&mut self, r: &RawRef, ctx: &FileCtx) -> Option<NodeIndex> {
        let g = self.g;
        let global = |i: NodeIndex| match r.kind {
            EdgeKind::Calls => g.free.contains(&i),
            EdgeKind::Imports => matches!(g.graph[i].kind, NodeKind::File | NodeKind::Module),
            _ => false,
        };
        self.resolve(
            &r.target,
            r.hint.as_deref(),
            r.member,
            ctx,
            &|k| r.kind.accepts(k),
            &global,
        )
    }

    /// Resolution order: a trusted qualifier (path, `self`, or a known
    /// receiver) picks among hinted candidates; otherwise the caller's file,
    /// then imported files; repo-wide unique matches only where `global` allows
    /// and never for untyped receivers. Ambiguity yields no edge.
    fn resolve(
        &mut self,
        target: &str,
        hint: Option<&str>,
        member: bool,
        ctx: &FileCtx,
        accept: &dyn Fn(NodeKind) -> bool,
        global: &dyn Fn(NodeIndex) -> bool,
    ) -> Option<NodeIndex> {
        let g = self.g;
        let ok = |i: &NodeIndex| accept(g.graph[*i].kind);
        let local: Vec<NodeIndex> = ctx
            .local
            .get(target)
            .into_iter()
            .flatten()
            .copied()
            .filter(ok)
            .collect();
        if let Some(h) = hint.filter(|h| !member || ctx.known.contains(h)) {
            let hinted: Vec<NodeIndex> = self.hinted(target, h).into_iter().filter(ok).collect();
            return match hinted.as_slice() {
                [one] => Some(*one),
                _ => unique(hinted.into_iter().filter(|i| local.contains(i))),
            };
        }
        if !local.is_empty() {
            return unique(local.into_iter());
        }
        let imported: Vec<NodeIndex> = self
            .in_files(target, &ctx.imported)
            .into_iter()
            .filter(ok)
            .collect();
        if !imported.is_empty() {
            return unique(imported.into_iter());
        }
        if member {
            return None;
        }
        unique(
            g.by_name(target)
                .iter()
                .copied()
                .filter(|i| ok(i) && global(*i)),
        )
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

fn segments(n: &Node) -> impl Iterator<Item = &str> {
    n.qualified_name
        .split([':', '.'])
        .chain(n.path.split(['/', '.']))
}

#[cfg(test)]
mod tests {
    use petgraph::visit::{EdgeRef, IntoEdgeReferences};

    use super::*;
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
