//! Several local repositories as one graph. Each keeps its own index; the
//! workspace adds a small store with what links them and joins everything in
//! memory. Ids become `repo:path::symbol`; a single repository never sees them.

mod facts;
mod http;
mod link;
mod manifest;
mod schema;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use rayon::prelude::*;
use redb::{ReadableTable, TableDefinition, TableError};
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::graph::CodeGraph;
use crate::lang::LanguageRegistry;
use crate::model::{EdgeKind, Node};
use crate::scan::{self, Stamp, relative};
use crate::storage::{GraphStore, META, decode, encode};
use crate::sync::{SyncReport, reconcile, sync_paths};
use facts::Facts;
use link::Linked;

/// Declares a workspace; its folder is what relative repository paths start from.
pub const FILE_NAME: &str = "rustiphy-workspace.toml";
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// `repo NUL path` -> cached facts of one file.
const FACTS: TableDefinition<&str, &[u8]> = TableDefinition::new("workspace_facts");
/// `kind NUL from NUL to` -> what proves the link.
const LINKS: TableDefinition<&str, &str> = TableDefinition::new("workspace_links");

/// Kinds of links between repositories, all on by default.
pub const LINK_KINDS: [EdgeKind; 3] =
    [EdgeKind::PackageDep, EdgeKind::Contract, EdgeKind::HttpCall];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    #[serde(skip)]
    pub root: PathBuf,
    workspace: Settings,
    #[serde(default)]
    pub repo: Vec<RepoConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    name: String,
    links: Option<Vec<EdgeKind>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub id: String,
    /// As written; absolute once loaded.
    pub path: PathBuf,
    /// Branch the working tree should be on. Only checked, never switched.
    pub branch: Option<String>,
    /// Files left out of the workspace, as `.gitignore` patterns.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Hosts this repository serves, for calls to absolute URLs.
    #[serde(default)]
    pub hosts: Vec<String>,
}

impl WorkspaceConfig {
    /// Reads and checks `path`, a workspace file or the folder holding one.
    pub fn load(path: &Path) -> Result<Self, CoreError> {
        let file = if path.is_dir() {
            path.join(FILE_NAME)
        } else {
            path.to_path_buf()
        };
        let text = scan::read_config(&file, MAX_FILE_BYTES).map_err(|source| CoreError::Io {
            path: file.clone(),
            source,
        })?;
        Self::parse(&file, &text).map_err(|reason| CoreError::Config { path: file, reason })
    }

    fn parse(file: &Path, text: &str) -> Result<Self, String> {
        let mut config: Self = toml_edit::de::from_str(text).map_err(|e| e.to_string())?;
        let file = std::path::absolute(file).map_err(|e| e.to_string())?;
        config.root = file.parent().unwrap_or(&file).to_path_buf();
        if config.workspace.name.trim().is_empty() {
            return Err("workspace.name is empty".to_owned());
        }
        for kind in config.workspace.links.iter().flatten() {
            if !LINK_KINDS.contains(kind) {
                return Err(format!(
                    "workspace.links: {} does not link repositories, use package_dep, contract or http_call",
                    kind.as_str()
                ));
            }
        }
        if config.repo.is_empty() {
            return Err("no [[repo]] declared".to_owned());
        }
        let mut seen: Vec<(String, PathBuf)> = Vec::new();
        for repo in &mut config.repo {
            let id = repo.id.clone();
            if !is_repo_id(&id) {
                return Err(format!(
                    "repo id {id:?} must start with a letter or digit and hold only letters, digits, '-', '_' and '.'"
                ));
            }
            // Case-insensitive: `Api` and `api` would be two names for one reader.
            if seen
                .iter()
                .any(|(other, _)| other.eq_ignore_ascii_case(&id))
            {
                return Err(format!("repo id {id:?} is declared twice"));
            }
            let path = lexical(&config.root.join(&repo.path));
            let real = path
                .canonicalize()
                .map_err(|e| format!("repo {id}: {}: {e}", path.display()))?;
            if !real.is_dir() {
                return Err(format!("repo {id}: {} is not a directory", path.display()));
            }
            if let Some((other, _)) = seen
                .iter()
                .find(|(_, p)| p.starts_with(&real) || real.starts_with(p))
            {
                return Err(format!(
                    "repos {other} and {id} overlap: {}",
                    path.display()
                ));
            }
            excludes(&path, &repo.exclude).map_err(|e| format!("repo {id}: exclude: {e}"))?;
            seen.push((id, real));
            repo.path = path;
        }
        Ok(config)
    }

    /// The workspace `dir` belongs to: declared in it, or in a parent folder that
    /// lists it as a repository.
    pub fn find(dir: &Path) -> Result<Option<Self>, CoreError> {
        if dir.join(FILE_NAME).is_file() {
            let config = Self::load(dir)?;
            config.check_contained()?;
            return Ok(Some(config));
        }
        let Some(file) = dir
            .ancestors()
            .skip(1)
            .map(|d| d.join(FILE_NAME))
            .find(|f| f.is_file())
        else {
            return Ok(None);
        };
        // A parent's mistake must not stop a repository that can work alone.
        let config = Self::load(&file)
            .and_then(|c| c.check_contained().map(|()| c))
            .inspect_err(|e| eprintln!("[workspace] ignored: {e}"))
            .ok();
        let real = dir.canonicalize().ok();
        Ok(config.filter(|c| {
            real.is_some() && c.repo.iter().any(|r| r.path.canonicalize().ok() == real)
        }))
    }

    /// A workspace file the user did not name may come with a cloned
    /// repository: it must not have folders outside its own read and written.
    fn check_contained(&self) -> Result<(), CoreError> {
        let root = self.root.canonicalize().ok();
        let inside = |path: &Path| {
            let real = path.canonicalize().ok();
            root.as_ref()
                .zip(real)
                .is_some_and(|(root, real)| real.starts_with(root))
        };
        let Some(repo) = self.repo.iter().find(|r| !inside(&r.path)) else {
            return Ok(());
        };
        Err(CoreError::Config {
            path: self.root.join(FILE_NAME),
            reason: format!(
                "repo {} is outside this folder: if you trust this file, pass --workspace {}",
                repo.id,
                self.root.display()
            ),
        })
    }

    pub fn name(&self) -> &str {
        &self.workspace.name
    }

    /// `<root>/.rustiphy-workspace/links.redb`.
    pub fn store_path(&self) -> PathBuf {
        self.root.join(".rustiphy-workspace").join("links.redb")
    }

    fn kinds(&self) -> BTreeSet<EdgeKind> {
        match &self.workspace.links {
            Some(kinds) => kinds.iter().copied().collect(),
            None => LINK_KINDS.into(),
        }
    }
}

/// Whether `id` can prefix node ids and paths without ambiguity.
pub fn is_repo_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// `path` without `.` and `..`, keeping the form the user wrote: canonical
/// Windows paths (`\\?\C:\`) would not match what file watchers report.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn excludes(root: &Path, patterns: &[String]) -> Result<Gitignore, ignore::Error> {
    let mut builder = GitignoreBuilder::new(root);
    for p in patterns {
        builder.add_line(None, p)?;
    }
    builder.build()
}

/// `repo:path`, with `/` separators.
pub fn global_path(repo: &str, path: &str) -> String {
    format!("{repo}:{path}")
}

/// `repo:path` for a file, `repo:path::symbol` for what it holds.
pub fn global_id(repo: &str, node: &Node) -> String {
    let file = global_path(repo, &node.path);
    match node
        .id
        .strip_prefix(&node.path)
        .and_then(|s| s.strip_prefix('#'))
    {
        Some(symbol) => format!("{}::{symbol}", link::id_path(&file)),
        None => file,
    }
}

/// What is remembered about one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// Content hash of an indexed file; empty for the others.
    hash: String,
    /// Disk state of a file the index does not hold.
    stamp: Option<Stamp>,
    lines: u32,
    facts: Facts,
}

/// One repository of an open workspace.
pub struct Repo {
    pub id: String,
    pub root: PathBuf,
    pub graph: CodeGraph,
    pub store: GraphStore,
    hosts: Vec<String>,
    exclude: Gitignore,
    facts: BTreeMap<String, Record>,
}

impl Repo {
    fn excludes(&self, rel: &str) -> bool {
        !self.exclude.is_empty()
            && self
                .exclude
                .matched_path_or_any_parents(rel, false)
                .is_ignore()
    }

    /// Whether `path` is inside the repository and outside its generated folders.
    fn watches(&self, path: &Path) -> bool {
        path.starts_with(&self.root) && !scan::is_excluded(&relative(&self.root, path))
    }

    /// Brings the facts in line with the graph and the disk. Returns the files whose record changed.
    fn refresh(&mut self) -> BTreeSet<String> {
        let known = &self.facts;
        let mut fresh: BTreeMap<String, Record> = self
            .graph
            .files
            .par_iter()
            .filter(|(rel, _)| !self.excludes(rel))
            .filter_map(|(rel, state)| {
                let file = &self.graph.graph()[state.nodes[0]];
                if let Some(same) = known.get(rel).filter(|r| r.hash == file.hash) {
                    return Some((rel.clone(), same.clone()));
                }
                let src = scan::read_source(&self.root.join(rel)).ok()?;
                let record = Record {
                    hash: file.hash.clone(),
                    stamp: None,
                    lines: file.end_line,
                    facts: facts::of_source(rel, state.lang, &src),
                };
                Some((rel.clone(), record))
            })
            .collect();
        let side = scan::named_files(&self.root, facts::is_side_file);
        let side: Vec<(String, Record)> = side
            .into_par_iter()
            .filter(|(rel, _)| !self.excludes(rel))
            .filter_map(|(rel, abs)| {
                let stamp = fs::metadata(&abs).ok().as_ref().and_then(Stamp::of);
                if let Some(same) = known
                    .get(&rel)
                    .filter(|r| stamp.is_some() && r.stamp == stamp)
                {
                    return Some((rel, same.clone()));
                }
                let src = scan::read_source(&abs).ok()?;
                let record = Record {
                    hash: String::new(),
                    stamp,
                    lines: src.lines().count().max(1) as u32,
                    facts: facts::of_side_file(&rel, &src),
                };
                Some((rel, record))
            })
            .collect();
        for (rel, record) in side {
            // With `lang-config` the index holds these files too: the richer record wins.
            fresh.insert(rel, record);
        }
        let changed = known
            .keys()
            .chain(fresh.keys())
            .filter(|rel| known.get(*rel) != fresh.get(*rel))
            .cloned()
            .collect();
        self.facts = fresh;
        changed
    }
}

/// What a build or a watcher batch did.
#[derive(Debug, Default)]
pub struct WorkspaceReport {
    /// Files parsed again, per repository.
    pub changed: Vec<usize>,
    /// Whether a watcher batch changed anything a query could show.
    pub updated: bool,
    pub errors: Vec<String>,
}

/// The joined graph, and what to add to each repository's community labels to get its own.
pub struct Federated {
    pub graph: CodeGraph,
    pub community_offsets: Vec<u32>,
}

/// Counts read from the link store without opening any repository.
#[derive(Debug, Default)]
pub struct StoredLinks {
    pub links: BTreeMap<String, usize>,
    pub unresolved: BTreeMap<String, usize>,
}

/// A link between two repositories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossLink<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub kind: EdgeKind,
    /// What proves it, such as `GET /users/{} at src/api.ts:12`.
    pub proof: &'a str,
}

pub struct Workspace {
    pub config: WorkspaceConfig,
    pub repos: Vec<Repo>,
    store: GraphStore,
    linked: Linked,
}

impl Workspace {
    /// Opens every index, creating the missing ones, re-reads what changed on
    /// disk and links the repositories. Indexes owned by another process are
    /// followed without being written.
    pub fn open(config: WorkspaceConfig) -> Result<(Self, WorkspaceReport), CoreError> {
        let store = GraphStore::open_or_create(&config.store_path())?;
        let mut facts = load_facts(&store)?;
        let cold = facts.is_empty();
        let opened: Vec<(Repo, usize, Vec<String>)> = config
            .repo
            .par_iter()
            .map(open_repo)
            .collect::<Result<_, _>>()?;
        let mut report = WorkspaceReport::default();
        let mut repos = Vec::new();
        for (mut repo, changed, errors) in opened {
            repo.facts = facts.remove(&repo.id).unwrap_or_default();
            report.changed.push(changed);
            report.errors.extend(errors);
            repos.push(repo);
        }
        let mut ws = Self {
            config,
            repos,
            store,
            linked: Linked::default(),
        };
        let changed: Vec<BTreeSet<String>> = ws.repos.iter_mut().map(Repo::refresh).collect();
        ws.relink(&changed, &facts)?;
        if cold && ws.store.is_writable() {
            ws.store.compact()?;
        }
        Ok((ws, report))
    }

    /// Applies the paths a file watcher reported.
    pub fn sync<'a>(
        &mut self,
        paths: impl Iterator<Item = &'a Path> + Clone,
    ) -> Result<WorkspaceReport, CoreError> {
        self.update(|repo| {
            let touched = paths.clone().any(|p| repo.watches(p));
            touched.then(|| {
                sync_paths(
                    &mut repo.graph,
                    Some(&repo.store),
                    &repo.root,
                    paths.clone(),
                )
            })
        })
    }

    /// Checks every file again.
    pub fn resync(&mut self) -> Result<WorkspaceReport, CoreError> {
        self.update(|repo| Some(reconcile(&mut repo.graph, Some(&repo.store), &repo.root)))
    }

    /// Runs `sync` on each repository; `None` says that it cannot have changed.
    fn update(
        &mut self,
        sync: impl Fn(&mut Repo) -> Option<Result<SyncReport, CoreError>>,
    ) -> Result<WorkspaceReport, CoreError> {
        let mut report = WorkspaceReport::default();
        let mut facts = Vec::new();
        for repo in &mut self.repos {
            let Some(done) = sync(repo).transpose()? else {
                report.changed.push(0);
                facts.push(BTreeSet::new());
                continue;
            };
            report.changed.push(done.changed.len());
            report
                .errors
                .extend(done.errors.iter().map(|e| format!("{}: {e}", repo.id)));
            facts.push(repo.refresh());
        }
        report.updated =
            facts.iter().any(|f| !f.is_empty()) || report.changed.iter().any(|&n| n > 0);
        if report.updated {
            self.relink(&facts, &BTreeMap::new())?;
        }
        Ok(report)
    }

    /// Whether this process writes the link store.
    pub fn is_writable(&self) -> bool {
        self.store.is_writable()
    }

    /// Shrinks every store this process writes.
    pub fn compact(&mut self) -> Result<(), CoreError> {
        for repo in &mut self.repos {
            repo.store.compact()?;
        }
        self.store.compact()?;
        Ok(())
    }

    /// Links between repositories, sorted.
    pub fn links(&self) -> impl Iterator<Item = CrossLink<'_>> {
        self.linked
            .links
            .iter()
            .map(|((from, to, kind), proof)| CrossLink {
                from,
                to,
                kind: *kind,
                proof,
            })
    }

    /// What was seen but could not be linked, by reason.
    pub fn unresolved(&self) -> &BTreeMap<String, usize> {
        &self.linked.unresolved
    }

    /// Links again and stores what changed. `gone` holds the stored facts of
    /// repositories the configuration no longer lists.
    fn relink(
        &mut self,
        changed: &[BTreeSet<String>],
        gone: &BTreeMap<String, BTreeMap<String, Record>>,
    ) -> Result<(), CoreError> {
        self.linked = link::link(&self.repos, &self.config.kinds());
        if self.store.is_writable() {
            self.persist(changed, gone)?;
        }
        Ok(())
    }

    fn persist(
        &self,
        changed: &[BTreeSet<String>],
        gone: &BTreeMap<String, BTreeMap<String, Record>>,
    ) -> Result<(), CoreError> {
        let links: BTreeMap<String, &str> = self
            .linked
            .links
            .iter()
            .map(|((from, to, kind), proof)| {
                (format!("{}\0{from}\0{to}", kind.as_str()), proof.as_str())
            })
            .collect();
        let unresolved = serde_json::to_string(&self.linked.unresolved).unwrap_or_default();
        // Every commit waits for the disk: skip it when nothing moved.
        if changed.iter().all(BTreeSet::is_empty)
            && gone.is_empty()
            && self.store.meta("unresolved")?.as_deref() == Some(&unresolved)
            && stored_links(&self.store)?
                .iter()
                .map(|(k, v)| (k, v.as_str()))
                .eq(links.iter().map(|(k, v)| (k, *v)))
        {
            return Ok(());
        }
        let outdated = self.store.meta("facts_version")?.as_deref() != Some(facts::VERSION);
        let txn = self.store.write()?;
        if outdated {
            txn.delete_table(FACTS)?;
        }
        {
            let mut table = txn.open_table(FACTS)?;
            for (repo, files) in self.repos.iter().zip(changed) {
                for rel in files {
                    let key = format!("{}\0{rel}", repo.id);
                    match repo.facts.get(rel) {
                        Some(record) => {
                            table.insert(key.as_str(), encode(record)?.as_slice())?;
                        }
                        None => {
                            table.remove(key.as_str())?;
                        }
                    }
                }
            }
            for (repo, files) in gone {
                for rel in files.keys() {
                    table.remove(format!("{repo}\0{rel}").as_str())?;
                }
            }
        }
        txn.delete_table(LINKS)?;
        {
            let mut table = txn.open_table(LINKS)?;
            for (key, proof) in &links {
                table.insert(key.as_str(), *proof)?;
            }
        }
        {
            let mut meta = txn.open_table(META)?;
            meta.insert("facts_version", facts::VERSION)?;
            meta.insert("unresolved", unresolved.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Every repository as one graph, with the links between them.
    ///
    /// shortcut: the joined graph is a copy rebuilt after each change, patch it in place
    /// when workspaces reach a size where that takes more than a moment.
    pub fn federate(&self) -> Federated {
        let mut graph = CodeGraph::default();
        graph.registry = LanguageRegistry::builtin();
        let mut community_offsets = Vec::new();
        let mut next = 0;
        for repo in &self.repos {
            community_offsets.push(next);
            let from = repo.graph.graph();
            let mut placed = HashMap::new();
            let mut last = next;
            for ix in repo.graph.nodes_by_id() {
                let n = &from[ix];
                if repo.excludes(&n.path) {
                    continue;
                }
                let label = next
                    + repo
                        .graph
                        .communities()
                        .get(&ix)
                        .copied()
                        .unwrap_or_default();
                last = last.max(label);
                let node = Node {
                    id: global_id(&repo.id, n),
                    path: global_path(&repo.id, &n.path),
                    ..n.clone()
                };
                placed.insert(ix, graph.add_foreign(node, repo.graph.lang_of(ix), label));
            }
            copy_edges(from, &placed, &mut graph);
            next = last + 1;
        }
        for extra in self.linked.extras.values() {
            // Parents sort before their symbols: `repo:path` is a prefix of the id.
            let parent = extra.parent.as_deref().and_then(|p| graph.index_of(p));
            let near = extra
                .handler
                .as_deref()
                .and_then(|h| graph.index_of(h))
                .or(parent);
            let label = near
                .and_then(|i| graph.communities().get(&i).copied())
                .unwrap_or(next);
            let ix = graph.add_foreign(extra.node.clone(), extra.lang, label);
            if let Some(parent) = parent {
                graph.connect(parent, ix, EdgeKind::Contains);
            }
            if let Some(handler) = extra.handler.as_deref().and_then(|h| graph.index_of(h)) {
                graph.connect(ix, handler, EdgeKind::Calls);
            }
        }
        for (from, to, kind) in self.linked.links.keys() {
            if let (Some(a), Some(b)) = (graph.index_of(from), graph.index_of(to)) {
                graph.connect(a, b, *kind);
            }
        }
        Federated {
            graph,
            community_offsets,
        }
    }

    /// Repository and root-relative path behind `repo:path`.
    pub fn locate<'a>(&self, path: &'a str) -> Option<(&Repo, &'a str)> {
        let (id, rel) = path.split_once(':')?;
        Some((self.repos.iter().find(|r| r.id == id)?, rel))
    }

    /// Working trees that are not on the branch the configuration asks for.
    pub fn branch_warnings(config: &WorkspaceConfig) -> Vec<String> {
        let mut out = Vec::new();
        for r in &config.repo {
            let Some(wanted) = &r.branch else { continue };
            match current_branch(&r.path) {
                Some(on) if on == *wanted => {}
                on => out.push(format!(
                    "{}: expected branch {wanted}, found {}",
                    r.id,
                    on.as_deref().unwrap_or("no branch")
                )),
            }
        }
        out
    }

    /// Link counts of the last build; `None` before the first one.
    pub fn stored(config: &WorkspaceConfig) -> Result<Option<StoredLinks>, CoreError> {
        if !config.store_path().is_file() {
            return Ok(None);
        }
        let store = GraphStore::open_or_create(&config.store_path())?;
        let mut out = StoredLinks::default();
        for key in stored_links(&store)?.keys() {
            let kind = key.split('\0').next().unwrap_or_default();
            *out.links.entry(kind.to_owned()).or_default() += 1;
        }
        let unresolved = store.meta("unresolved")?.unwrap_or_default();
        out.unresolved = serde_json::from_str(&unresolved).unwrap_or_default();
        Ok(Some(out))
    }
}

/// The part of a federated graph that `repos` hold. Nodes of the other
/// repositories are gone, with every edge that touches them.
pub fn restrict(graph: &CodeGraph, repos: &BTreeSet<String>) -> CodeGraph {
    let mut out = CodeGraph::default();
    out.registry = graph.registry.clone();
    let from = graph.graph();
    let mut placed = HashMap::new();
    for ix in graph.nodes_by_id() {
        let n = &from[ix];
        if !n
            .path
            .split_once(':')
            .is_some_and(|(id, _)| repos.contains(id))
        {
            continue;
        }
        let label = graph.communities().get(&ix).copied().unwrap_or_default();
        placed.insert(ix, out.add_foreign(n.clone(), graph.lang_of(ix), label));
    }
    copy_edges(from, &placed, &mut out);
    out
}

/// Copies the edges whose two ends were placed in `to`.
fn copy_edges(
    from: &StableDiGraph<Node, EdgeKind>,
    placed: &HashMap<NodeIndex, NodeIndex>,
    to: &mut CodeGraph,
) {
    for e in from.edge_indices() {
        let ends = from.edge_endpoints(e).zip(from.edge_weight(e));
        if let Some(((a, b), kind)) = ends {
            if let (Some(&a), Some(&b)) = (placed.get(&a), placed.get(&b)) {
                to.connect(a, b, *kind);
            }
        }
    }
}

/// Branch of a working tree or linked worktree, read from its `HEAD`.
fn current_branch(root: &Path) -> Option<String> {
    let mut git = root.join(".git");
    if git.is_file() {
        let link = fs::read_to_string(&git).ok()?;
        git = root.join(link.strip_prefix("gitdir:")?.trim());
    }
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    Some(head.strip_prefix("ref: refs/heads/")?.trim().to_owned())
}

fn open_repo(config: &RepoConfig) -> Result<(Repo, usize, Vec<String>), CoreError> {
    let root = &config.path;
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root))?;
    let (graph, changed, errors) = match store.load_graph()? {
        Some(mut graph) => {
            let report = reconcile(&mut graph, Some(&store), root)?;
            (graph, report.changed.len(), report.errors)
        }
        None => {
            let mut scan = scan::scan(root)?;
            let graph = CodeGraph::take_scan(&mut scan);
            if store.is_writable() {
                store.save_full_graph(&graph, root)?;
            }
            let files = graph.files().count();
            (graph, files, scan.errors)
        }
    };
    let exclude = excludes(root, &config.exclude)?;
    let repo = Repo {
        id: config.id.clone(),
        root: root.clone(),
        graph,
        store,
        hosts: config.hosts.clone(),
        exclude,
        facts: BTreeMap::new(),
    };
    let errors = errors
        .iter()
        .map(|e| format!("{}: {e}", config.id))
        .collect();
    Ok((repo, changed, errors))
}

/// Cached facts by repository and path; empty when another version wrote them.
fn load_facts(store: &GraphStore) -> Result<BTreeMap<String, BTreeMap<String, Record>>, CoreError> {
    let mut out: BTreeMap<String, BTreeMap<String, Record>> = BTreeMap::new();
    if store.meta("facts_version")?.as_deref() != Some(facts::VERSION) {
        return Ok(out);
    }
    let txn = store.read()?;
    let table = match txn.open_table(FACTS) {
        Err(TableError::TableDoesNotExist(_)) => return Ok(out),
        table => table?,
    };
    for entry in table.iter()? {
        let (key, value) = entry?;
        // An unreadable record is simply extracted again.
        if let (Some((repo, rel)), Ok(record)) =
            (key.value().split_once('\0'), decode(value.value()))
        {
            out.entry(repo.to_owned())
                .or_default()
                .insert(rel.to_owned(), record);
        }
    }
    Ok(out)
}

fn stored_links(store: &GraphStore) -> Result<BTreeMap<String, String>, CoreError> {
    let txn = store.read()?;
    let table = match txn.open_table(LINKS) {
        Err(TableError::TableDoesNotExist(_)) => return Ok(BTreeMap::new()),
        table => table?,
    };
    let mut out = BTreeMap::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        out.insert(key.value().to_owned(), value.value().to_owned());
    }
    Ok(out)
}
