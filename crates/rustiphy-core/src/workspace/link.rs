//! Joins the facts of every repository. A link needs one possible target: when
//! two repositories could answer, neither is linked and the reason is counted.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::facts::{DYNAMIC, Facts, HttpCall, Reference, Route, Router};
use super::http::join;
use super::manifest::{Dependency, Ecosystem, Manifest};
use super::{Repo, global_id, global_path};
use crate::extract::{FieldType, RawRef};
use crate::graph::CodeGraph;
use crate::imports::{DEFAULT, STAR, is_module, strip_index};
use crate::jsconfig::strip_js_ext;
use crate::lang::Lang;
use crate::model::{EdgeKind, MAX_PATH_BYTES, Node, NodeKind};
use crate::outline::{PACKAGE, file_node, join_path};
use petgraph::stable_graph::NodeIndex;

/// A node the local indexes do not hold: a route, an operation, a manifest.
#[derive(Debug, Clone)]
pub(super) struct Extra {
    pub node: Node,
    pub lang: Lang,
    /// Global id of the node containing it.
    pub parent: Option<String>,
    /// Global id of the function serving a route.
    pub handler: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct Linked {
    pub extras: BTreeMap<String, Extra>,
    /// `(from, to, kind)` to what proves the link.
    pub links: BTreeMap<(String, String, EdgeKind), String>,
    /// What could not be linked, by reason.
    pub unresolved: BTreeMap<String, usize>,
}

/// An endpoint of one repository with its full path.
struct Endpoint {
    repo: usize,
    method: String,
    segments: Vec<Segment>,
    /// What a link to it points at.
    id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Static(String),
    Param,
}

/// Segments of a declared path; `None` for wildcards and partial parameters.
fn route_segments(path: &str) -> Option<Vec<Segment>> {
    let segment = |s: &str| {
        let inner = |open, close| s.strip_prefix(open)?.strip_suffix(close);
        if let Some(name) = s.strip_prefix(':') {
            return (!name.ends_with(['?', '*', '+'])).then_some(Segment::Param);
        }
        if let Some(name) = inner('{', '}') {
            let wild = name.starts_with('*') || name.ends_with(":path") || name.contains(":.*");
            return (!wild).then_some(Segment::Param);
        }
        if let Some(name) = inner('<', '>') {
            return (!name.starts_with("path:")).then_some(Segment::Param);
        }
        if let Some(name) = inner('[', ']') {
            return (!name.starts_with(['.', '['])).then_some(Segment::Param);
        }
        (!s.contains(['*', '{', '<', ':', '(', '['])).then(|| Segment::Static(s.to_owned()))
    };
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(segment)
        .collect()
}

/// Host and segments of a called URL; `None` when either is a run-time value.
fn url_segments(url: &str) -> Option<(Option<String>, Vec<Segment>)> {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let (host, path) = match url.split_once("://") {
        Some(("http" | "https", rest)) => {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            (Some(host), path)
        }
        Some(_) => return None,
        None => (None, url.starts_with('/').then_some(url)?),
    };
    if host.is_some_and(|h| h.contains(DYNAMIC)) {
        return None;
    }
    let segments = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().eq([DYNAMIC]) {
                Some(Segment::Param)
            } else {
                (!s.contains(DYNAMIC)).then(|| Segment::Static(s.to_owned()))
            }
        })
        .collect::<Option<_>>()?;
    Some((host.map(str::to_ascii_lowercase), segments))
}

/// Number of literal segments in common, when `called` can reach `declared`.
fn matches(called: &[Segment], declared: &[Segment]) -> Option<usize> {
    if called.len() != declared.len() {
        return None;
    }
    let mut exact = 0;
    for pair in called.iter().zip(declared) {
        match pair {
            (_, Segment::Param) => {}
            (a, b) if a == b => exact += 1,
            _ => return None,
        }
    }
    Some(exact)
}

fn is_loopback(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    matches!(name, "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]")
}

/// The only item, if there is exactly one.
fn single<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    items.next().filter(|_| items.next().is_none())
}

pub(super) fn link(repos: &[Repo], kinds: &BTreeSet<EdgeKind>) -> Linked {
    let mut linker = Linker {
        repos,
        out: Linked::default(),
    };
    let on = |k| kinds.contains(&k);
    if on(EdgeKind::PackageDep) {
        linker.packages();
    }
    if on(EdgeKind::HttpCall) || on(EdgeKind::Contract) {
        linker.http(on(EdgeKind::HttpCall), on(EdgeKind::Contract));
    }
    if on(EdgeKind::Contract) {
        linker.schemas();
        linker.protos();
        linker.graphql();
        linker.contract_paths();
    }
    linker.out
}

struct Linker<'r> {
    repos: &'r [Repo],
    out: Linked,
}

impl<'r> Linker<'r> {
    fn facts(&self) -> impl Iterator<Item = (usize, &'r str, &'r Facts)> + use<'r> {
        let repos = self.repos.iter().enumerate();
        repos.flat_map(|(r, repo)| {
            repo.facts
                .iter()
                .map(move |(p, rec)| (r, p.as_str(), &rec.facts))
        })
    }

    fn id(&self, repo: usize, node: &Node) -> String {
        global_id(&self.repos[repo].id, node)
    }

    /// Smallest symbol around a line of an indexed file.
    fn at(&self, repo: usize, rel: &str, line: u32) -> Option<String> {
        let g = &self.repos[repo].graph;
        Some(self.id(repo, &g.graph()[g.enclosing(rel, line)?]))
    }

    fn miss(&mut self, reason: &str) {
        *self.out.unresolved.entry(reason.to_owned()).or_default() += 1;
    }

    fn connect(&mut self, from: String, to: String, kind: EdgeKind, proof: String) {
        self.out.links.entry((from, to, kind)).or_insert(proof);
    }

    /// The file node of `rel`, made up when the index leaves the file out.
    fn file(&mut self, repo: usize, rel: &str) -> String {
        let r = &self.repos[repo];
        let id = global_path(&r.id, rel);
        if !r.graph.has_file(rel) && !self.out.extras.contains_key(&id) {
            let node = Node {
                id: id.clone(),
                name: rel.rsplit('/').next().unwrap_or(rel).to_owned(),
                qualified_name: id.clone(),
                path: id.clone(),
                end_line: r.facts.get(rel).map_or(1, |rec| rec.lines),
                ..file_node(rel, "")
            };
            self.add(node, rel, None, None);
        }
        id
    }

    fn add(&mut self, node: Node, rel: &str, parent: Option<String>, handler: Option<String>) {
        let ext = rel.rsplit('.').next().unwrap_or_default();
        let lang = Lang::named(match ext {
            "yml" => "yaml",
            "mod" => "go",
            other => other,
        });
        let extra = Extra {
            node,
            lang,
            parent,
            handler,
        };
        self.out.extras.insert(extra.node.id.clone(), extra);
    }

    /// Adds a symbol of `rel` the index does not hold and returns its id.
    fn symbol(
        &mut self,
        (repo, rel): (usize, &str),
        (kind, name, qualified): (NodeKind, &str, &str),
        (start_line, end_line): (u32, u32),
        signature: String,
        handler: Option<String>,
    ) -> String {
        let parent = self.file(repo, rel);
        let base = format!("{}::{qualified}", id_path(&parent));
        let mut id = base.clone();
        let mut n = 1;
        // With `lang-config` the index holds the top-level keys of these files.
        let local = format!("{rel}#{qualified}");
        let indexed = self.repos[repo].graph.index_of(&local).is_some();
        while self.out.extras.contains_key(&id) || n == 1 && indexed {
            n += 1;
            id = format!("{base}~{n}");
        }
        let node = Node {
            id: id.clone(),
            kind,
            name: name.to_owned(),
            qualified_name: qualified.to_owned(),
            path: parent.clone(),
            start_line,
            end_line,
            hash: crate::extract::hash(&signature),
            signature,
        };
        self.add(node, rel, Some(parent), handler);
        id
    }

    // Packages

    fn packages(&mut self) {
        let manifests: Vec<(usize, &str, &Manifest)> = self
            .facts()
            .filter_map(|(r, p, f)| Some((r, p, f.manifest.as_ref()?)))
            .collect();
        for &(repo, rel, manifest) in &manifests {
            for dep in &manifest.deps {
                let same = manifests.iter().filter(|(_, _, m)| {
                    m.ecosystem == manifest.ecosystem && m.name.as_deref() == Some(&dep.name)
                });
                let provider = match &dep.path {
                    // A path says exactly where: the name must agree, not decide.
                    Some(path) => {
                        let target = self.repos[repo].root.join(directory(rel)).join(path);
                        let target = target.canonicalize().ok();
                        single(same.filter(|(r, p, _)| {
                            target.is_some()
                                && self.repos[*r].root.join(directory(p)).canonicalize().ok()
                                    == target
                        }))
                    }
                    None => {
                        let named: Vec<_> = same.collect();
                        // The repository's own package of that name comes first.
                        if named.iter().any(|(r, ..)| *r == repo) {
                            continue;
                        }
                        if named.len() > 1 {
                            self.miss("package name published by several repositories");
                            continue;
                        }
                        named.first().copied()
                    }
                };
                let Some(&(to, to_rel, provided)) = provider.filter(|(r, ..)| *r != repo) else {
                    continue;
                };
                let (from_id, to_id) = (self.file(repo, rel), self.file(to, to_rel));
                let proof = format!("{rel} depends on {}", dep.name);
                self.connect(from_id, to_id, EdgeKind::PackageDep, proof);
                self.package_uses((repo, rel, dep), (to, to_rel, provided));
            }
        }
    }

    /// Links the symbols imported from a dependency to their definitions.
    fn package_uses(
        &mut self,
        (repo, rel, dep): (usize, &str, &Dependency),
        (to, to_rel, provided): (usize, &str, &Manifest),
    ) {
        let (user, owner) = (&self.repos[repo].graph, &self.repos[to].graph);
        let (scope, home) = (directory(rel), directory(to_rel));
        let family = match provided.ecosystem {
            Ecosystem::Cargo => Lang::RUST,
            Ecosystem::Npm => Lang::TYPESCRIPT,
            Ecosystem::Python => Lang::PYTHON,
            Ecosystem::Go => return,
        };
        let npm_module = strip_index(dep.import.trim_start_matches('@'));
        let entry = provided
            .entries
            .iter()
            .filter_map(|e| join_path(to_rel, e))
            .chain(entry_names(home))
            .find(|e| owner.has_file(e));
        let mut modules: HashMap<&str, Option<String>> = HashMap::new();
        let mut found = Vec::new();
        {
            let js = JsTypes {
                user,
                owner,
                npm_module,
                entry: entry.as_deref(),
                to_rel,
                provided,
            };
            for (path, state) in &user.files {
                if !state.lang.shares_symbols_with(family) || !within(path, scope) {
                    continue;
                }
                // Rust calls lose the crate they were imported from: `use` names it.
                let used: HashSet<&str> = state
                    .refs
                    .iter()
                    .filter(|r| {
                        r.kind == EdgeKind::Imports && r.hint.as_deref() == Some(&dep.import)
                    })
                    .map(|r| r.target.as_str())
                    .collect();
                for r in &state.refs {
                    let target = match provided.ecosystem {
                        Ecosystem::Cargo => {
                            let direct = r.hint.as_deref() == Some(&dep.import);
                            let imported = r.hint.is_none() && used.contains(r.target.as_str());
                            ((direct || imported) && !r.member)
                                .then(|| crate_root_symbol(owner, home, &r.target))
                                .flatten()
                        }
                        Ecosystem::Npm => {
                            let located = if r.typed {
                                js.typed_member(path, r)
                            } else if !r.member && r.module.is_none() {
                                js.self_member(path, r)
                            } else {
                                r.module
                                    .as_deref()
                                    .and_then(|m| {
                                        let sub = m.strip_prefix(npm_module)?;
                                        let file = if sub.is_empty() {
                                            entry.as_deref()
                                        } else {
                                            let sub = sub.strip_prefix('/')?;
                                            let found = modules.entry(m).or_insert_with(|| {
                                                // `@/ui/button` reads like a package named `ui`.
                                                let own = user.files().any(|f| is_module(f, m));
                                                (!own).then(|| {
                                                    subpath_file(owner, to_rel, provided, sub)
                                                })?
                                            });
                                            found.as_deref()
                                        }?;
                                        owner.exposed(file, &r.target)
                                    })
                                    .map(|node| Located {
                                        side: Side::Owner,
                                        node,
                                    })
                            };
                            located.filter(|l| l.side == Side::Owner).map(|l| l.node)
                        }
                        _ => r.module.as_deref().and_then(|m| {
                            let file = modules.entry(m).or_insert_with(|| {
                                if m.starts_with('/')
                                    || m.is_empty()
                                    || user.files().any(|f| is_module(f, m))
                                {
                                    return None;
                                }
                                let dirs = [home.to_owned(), join(home, "src")];
                                let dirs = dirs.map(|d| join(&d, m));
                                single(
                                    owner
                                        .files()
                                        .filter(|f| dirs.iter().any(|d| is_module(f, d))),
                                )
                                .map(str::to_owned)
                            });
                            owner.exposed(file.as_deref()?, &r.target)
                        }),
                    };
                    let (Some(target), crate::extract::RefSource::Local(i)) = (target, &r.source)
                    else {
                        continue;
                    };
                    let from = &user.graph()[state.nodes[*i]];
                    found.push((
                        self.id(repo, from),
                        self.id(to, &owner.graph()[target]),
                        if r.typed {
                            format!("{path} calls it on a type from {}", dep.name)
                        } else {
                            format!("{path} imports it from {}", dep.name)
                        },
                    ));
                }
            }
        }
        for (from, target, proof) in found {
            self.connect(from, target, EdgeKind::PackageDep, proof);
        }
    }

    // HTTP

    fn http(&mut self, calls: bool, contracts: bool) {
        let operations = self.operations();
        let mut routes = self.routes();
        routes.extend(self.next_routes());
        if contracts {
            for route in &routes {
                let hits = operations.iter().filter(|o| {
                    o.segments == route.segments
                        && (route.method == "ANY" || o.method == route.method)
                });
                let hits: Vec<&Endpoint> = hits.collect();
                let specs: BTreeSet<usize> = hits.iter().map(|o| o.repo).collect();
                if specs.contains(&route.repo) {
                    continue;
                }
                if specs.len() > 1 {
                    self.miss("route described by several contracts");
                    continue;
                }
                for op in hits {
                    let proof = "same method and path".to_owned();
                    self.connect(route.id.clone(), op.id.clone(), EdgeKind::Contract, proof);
                }
            }
        }
        for (repo, rel, facts) in self.facts() {
            for call in &facts.calls {
                self.call(
                    (repo, rel, facts, call),
                    (&routes, calls),
                    (&operations, contracts),
                );
            }
        }
    }

    fn call(
        &mut self,
        (repo, rel, facts, call): (usize, &str, &Facts, &HttpCall),
        (routes, link_routes): (&[Endpoint], bool),
        (operations, link_operations): (&[Endpoint], bool),
    ) {
        let url = match &call.client {
            None => Some(call.url.clone()),
            Some(client) => {
                let Some(base) = self.client_base(repo, rel, facts, client) else {
                    return;
                };
                base.map(|b| {
                    if call.url.contains("://") {
                        call.url.clone()
                    } else {
                        under(&b, &call.url)
                    }
                })
            }
        };
        let parsed = url.as_deref().and_then(url_segments);
        let (Some((host, path)), Some(method)) = (parsed, &call.method) else {
            return self.miss("HTTP call with a run-time URL or method");
        };
        let Some(from) = self.at(repo, rel, call.line) else {
            return;
        };
        // A named host must be claimed by a repository: any other API may share its paths.
        let claimed: Option<HashSet<usize>> = match host.as_deref() {
            Some(h) if !is_loopback(h) => {
                let name = h.rsplit_once(':').map_or(h, |(name, _)| name);
                let owners = self.repos.iter().enumerate().filter(|(_, r)| {
                    r.hosts
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case(h) || x.eq_ignore_ascii_case(name))
                });
                Some(owners.map(|(i, _)| i).collect())
            }
            _ => None,
        };
        if claimed.as_ref().is_some_and(HashSet::is_empty) {
            return self.miss("HTTP call to a host no repository declares");
        }
        let reach =
            |all: &[Endpoint], claimed: Option<&HashSet<usize>>| -> Vec<(usize, usize, String)> {
                all.iter()
                    .filter(|e| claimed.is_none_or(|c| c.contains(&e.repo)))
                    .filter(|e| e.method == *method || e.method == "ANY")
                    .filter_map(|e| Some((matches(&path, &e.segments)?, e.repo, e.id.clone())))
                    .collect()
            };
        let mut linked = false;
        let mut ambiguous = false;
        let mut local = false;
        for (all, enabled, kind) in [
            (routes, link_routes, EdgeKind::HttpCall),
            (operations, link_operations, EdgeKind::Contract),
        ] {
            // A contract may live apart from the service its host belongs to.
            let owners = claimed.as_ref().filter(|_| kind == EdgeKind::HttpCall);
            let hits = reach(all, owners);
            let repos: BTreeSet<usize> = hits.iter().map(|h| h.1).collect();
            if repos.contains(&repo) {
                local = true;
                break;
            }
            let best = hits.iter().map(|h| h.0).max();
            let mut top = hits.iter().filter(|h| Some(h.0) == best).map(|h| &h.2);
            match (repos.len(), top.next(), top.next()) {
                (1, Some(to), None) => {
                    linked = true;
                    if enabled {
                        let shown = call.url.replace(DYNAMIC, "{}");
                        let proof = format!("{method} {shown} at {rel}:{}", call.line);
                        self.connect(from.clone(), to.clone(), kind, proof);
                    }
                }
                (0, ..) => {}
                _ => ambiguous = true,
            }
        }
        if ambiguous {
            self.miss("HTTP call several endpoints could answer");
        } else if !linked && !local {
            self.miss("HTTP call no known route answers");
        }
    }

    /// Base URL of an HTTP client: `None` when `client` is not one, `Some(None)`
    /// when its base is only known at run time.
    fn client_base(
        &self,
        repo: usize,
        rel: &str,
        facts: &Facts,
        client: &Reference,
    ) -> Option<Option<String>> {
        let (facts, name) = match &client.module {
            None => (facts, client.name.as_str()),
            Some(module) => {
                let file = single(self.modules(repo, rel, module))?;
                let facts = &self.repos[repo].facts.get(file)?.facts;
                (facts, exported(facts, &client.name)?)
            }
        };
        let found = facts.clients.iter().find(|c| c.name == name)?;
        Some(found.base.clone())
    }

    /// Files of a repository an import in `rel` may mean by `module`.
    fn modules<'a>(
        &self,
        repo: usize,
        rel: &str,
        module: &'a str,
    ) -> impl Iterator<Item = &'r str> + use<'a, 'r> {
        let g: &'r CodeGraph = &self.repos[repo].graph;
        let lang = g.file_language(rel).map(|(lang, _)| lang);
        g.files().filter(move |f| {
            is_module(f, module)
                && g.file_language(f)
                    .is_some_and(|(l, _)| lang.is_some_and(|x| l.shares_symbols_with(x)))
        })
    }

    fn operations(&mut self) -> Vec<Endpoint> {
        let mut out = Vec::new();
        for (repo, rel, facts) in self.facts() {
            let Some(doc) = &facts.openapi else {
                continue;
            };
            for op in &doc.operations {
                let name = format!("{} {}", op.method, op.path);
                let signature = match &op.id {
                    Some(id) => format!("{name} operationId={id}"),
                    None => name.clone(),
                };
                let lines = (op.start, op.end);
                let kind = (NodeKind::Route, name.as_str(), name.as_str());
                let id = self.symbol((repo, rel), kind, lines, signature, None);
                for base in &doc.bases {
                    if let Some(segments) = route_segments(&join(base, &op.path)) {
                        out.push(Endpoint {
                            repo,
                            method: op.method.clone(),
                            segments,
                            id: id.clone(),
                        });
                    }
                }
            }
            for (name, start, end) in &doc.schemas {
                let kind = (NodeKind::Struct, name.as_str(), name.as_str());
                self.symbol(
                    (repo, rel),
                    kind,
                    (*start, *end),
                    format!("schema {name}"),
                    None,
                );
            }
        }
        out
    }

    fn routes(&mut self) -> Vec<Endpoint> {
        let mut out = Vec::new();
        for repo in 0..self.repos.len() {
            let mounts = Mounts::of(self, repo);
            let files = self.repos[repo].facts.iter();
            for (rel, rec) in files {
                for route in &rec.facts.routes {
                    let prefixes = mounts.prefixes(rel, &route.router);
                    if prefixes.is_empty() {
                        self.miss("route on a router with no proven mount");
                    }
                    let handler = self.handler(repo, rel, route);
                    for prefix in prefixes {
                        let path = join(&prefix, &route.path);
                        let path = if path.is_empty() { "/" } else { &path };
                        let lines = (route.start, route.end);
                        out.extend(self.endpoint(
                            (repo, rel),
                            &route.method,
                            path,
                            lines,
                            handler.clone(),
                        ));
                    }
                }
            }
        }
        out
    }

    fn endpoint(
        &mut self,
        (repo, rel): (usize, &str),
        method: &str,
        path: &str,
        lines: (u32, u32),
        handler: Option<String>,
    ) -> Option<Endpoint> {
        let name = format!("{method} {path}");
        let kind = (NodeKind::Route, name.as_str(), name.as_str());
        let id = self.symbol((repo, rel), kind, lines, name.clone(), handler);
        let Some(segments) = route_segments(path) else {
            self.miss("route with a wildcard");
            return None;
        };
        Some(Endpoint {
            repo,
            method: method.to_owned(),
            segments,
            id,
        })
    }

    /// The function a route names: in its file, else the only one its file refers to.
    fn handler(&self, repo: usize, rel: &str, route: &Route) -> Option<String> {
        let name = route.handler.as_deref()?;
        let g = &self.repos[repo].graph;
        let graph = g.graph();
        let state = g.files.get(rel)?;
        let called = |i: &petgraph::stable_graph::NodeIndex| {
            graph[*i].name == name && EdgeKind::Calls.accepts(graph[*i].kind)
        };
        let own: Vec<_> = state.nodes.iter().copied().filter(called).collect();
        let found = if own.is_empty() {
            let out = state.nodes.iter().flat_map(|&n| graph.neighbors(n));
            out.filter(called).collect()
        } else {
            BTreeSet::from_iter(own)
        };
        single(found.into_iter()).map(|i| self.id(repo, &graph[i]))
    }

    /// Next.js: `app/**/route.ts` exports one function per method, and
    /// `pages/api/**` one handler for all of them.
    fn next_routes(&mut self) -> Vec<Endpoint> {
        let mut out = Vec::new();
        for (repo, manifest, facts) in self.facts() {
            let next = |m: &Manifest| m.deps.iter().any(|d| d.name == "next");
            if !facts.manifest.as_ref().is_some_and(next) {
                continue;
            }
            let g = &self.repos[repo].graph;
            let home = directory(manifest);
            for (rel, state) in &g.files {
                let Some(inner) = rel.strip_prefix(home).map(|r| r.trim_start_matches('/')) else {
                    continue;
                };
                let inner = inner.strip_prefix("src/").unwrap_or(inner);
                let Some((stem, ext)) = inner.rsplit_once('.') else {
                    continue;
                };
                if !matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mjs") {
                    continue;
                }
                let app = stem
                    .strip_prefix("app/")
                    .and_then(|s| s.strip_suffix("route"));
                let page = stem
                    .strip_prefix("pages/")
                    .filter(|s| s.starts_with("api/"));
                let Some(raw) = app.or(page) else {
                    continue;
                };
                // `(group)` folders do not show in the URL.
                let parts = raw.split('/').filter(|s| !s.starts_with('('));
                let path = parts.fold(String::new(), |out, s| join(&out, s));
                let path = path.strip_suffix("/index").unwrap_or(&path);
                let mut handlers: Vec<(String, u32, u32, Option<String>)> = Vec::new();
                if app.is_some() {
                    for &i in &state.nodes[1..] {
                        let n = &g.graph()[i];
                        let verbs = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
                        if verbs.contains(&n.qualified_name.as_str()) {
                            let id = self.id(repo, n);
                            handlers.push((n.name.clone(), n.start_line, n.end_line, Some(id)));
                        }
                    }
                } else if let Some(i) = g.exposed(rel, DEFAULT) {
                    let n = &g.graph()[i];
                    let id = self.id(repo, n);
                    handlers.push(("ANY".to_owned(), n.start_line, n.end_line, Some(id)));
                }
                for (method, start, end, handler) in handlers {
                    out.extend(self.endpoint((repo, rel), &method, path, (start, end), handler));
                }
            }
        }
        out
    }

    // Contracts

    fn schemas(&mut self) {
        let mut specs: HashMap<&str, Vec<(usize, &str)>> = HashMap::new();
        for (repo, rel, facts) in self.facts() {
            for (name, ..) in facts.openapi.iter().flat_map(|d| &d.schemas) {
                specs.entry(name).or_default().push((repo, rel));
            }
        }
        for (repo, rel, facts) in self.facts() {
            for used in &facts.schema_uses {
                match specs.get(used.name.as_str()).map(Vec::as_slice) {
                    Some([(to, spec)]) if *to != repo => {
                        let to = format!(
                            "{}::{}",
                            id_path(&global_path(&self.repos[*to].id, spec)),
                            used.name
                        );
                        if let Some(from) = self.at(repo, rel, used.line) {
                            let proof = format!("generated type at {rel}:{}", used.line);
                            self.connect(from, to, EdgeKind::Contract, proof);
                        }
                    }
                    Some([_, _, ..]) => self.miss("schema described by several contracts"),
                    _ => {}
                }
            }
        }
    }

    /// Code reaches a Protobuf file through the module generated from it:
    /// `users_pb2`, `users_pb`, `include_proto!("users.v1")` or `go_package`.
    fn protos(&mut self) {
        let protos: Vec<(usize, &str, &super::facts::ProtoFile)> = self
            .facts()
            .filter_map(|(r, p, f)| Some((r, p, f.proto.as_ref()?)))
            .collect();
        if protos.is_empty() {
            return;
        }
        for repo in 0..self.repos.len() {
            let r = &self.repos[repo];
            let modules: BTreeSet<&(String, String)> = r
                .facts
                .values()
                .flat_map(|rec| &rec.facts.proto_modules)
                .collect();
            let mut found: Vec<(String, String, String)> = Vec::new();
            let mut ambiguous = 0;
            for (rel, state) in &r.graph.files {
                let graph = r.graph.graph();
                let mut via: HashMap<&str, &str> = HashMap::new();
                if state.lang == Lang::RUST {
                    for i in state.refs.iter().filter(|i| i.kind == EdgeKind::Imports) {
                        via.extend(i.hint.as_deref().map(|h| (i.target.as_str(), h)));
                    }
                }
                for reference in &state.refs {
                    let target = reference.target.as_str();
                    let sources: Vec<_> = if state.lang == Lang::RUST {
                        let hint = reference
                            .hint
                            .as_deref()
                            .or_else(|| via.get(target).copied());
                        let Some(hint) = hint.filter(|_| !reference.member && !modules.is_empty())
                        else {
                            continue;
                        };
                        protos
                            .iter()
                            .filter(|(_, _, p)| {
                                let mut own = modules.iter().filter(|(_, pkg)| *pkg == p.package);
                                own.any(|(module, _)| module == hint)
                                    || own_service_module(hint, target)
                                        && modules.iter().any(|(_, pkg)| *pkg == p.package)
                            })
                            .collect()
                    } else {
                        let Some(module) = reference.module.as_deref() else {
                            continue;
                        };
                        let package = module.strip_prefix(PACKAGE);
                        let stem = generated_stem(module.rsplit('/').next().unwrap_or(module));
                        protos
                            .iter()
                            .filter(|(_, path, p)| match (package, stem) {
                                (Some(package), _) => p.go_package.as_deref() == Some(package),
                                (None, Some(stem)) => file_stem(path) == stem,
                                _ => false,
                            })
                            .collect()
                    };
                    let hits: BTreeSet<(usize, String)> = sources
                        .into_iter()
                        .filter_map(|&(to, path, _)| {
                            let g = &self.repos[to].graph;
                            let nodes = g.files.get(path)?.nodes[1..].iter();
                            let n = nodes.map(|&i| &g.graph()[i]).find(|n| {
                                n.name == target
                                    || n.kind == NodeKind::Interface
                                        && is_service_type(target, &n.name)
                            })?;
                            Some((to, self.id(to, n)))
                        })
                        .collect();
                    let crate::extract::RefSource::Local(source) = &reference.source else {
                        continue;
                    };
                    match hits.iter().collect::<Vec<_>>().as_slice() {
                        [(to, id)] if *to != repo => {
                            let from = self.id(repo, &graph[state.nodes[*source]]);
                            found.push((
                                from,
                                id.clone(),
                                format!("generated {target} used in {rel}"),
                            ));
                        }
                        [_, _, ..] if hits.iter().all(|(to, _)| *to != repo) => ambiguous += 1,
                        _ => {}
                    }
                }
            }
            for (from, to, proof) in found {
                self.connect(from, to, EdgeKind::Contract, proof);
            }
            for _ in 0..ambiguous {
                self.miss("Protobuf type defined by several repositories");
            }
        }
    }

    fn graphql(&mut self) {
        let mut fields: HashMap<(&str, &str), Vec<(usize, String)>> = HashMap::new();
        for (repo, rel, facts) in self.facts() {
            for f in &facts.graphql_fields {
                let qualified = format!("{}.{}", f.owner, f.name);
                let kind = (NodeKind::Method, f.name.as_str(), qualified.as_str());
                let id = self.symbol(
                    (repo, rel),
                    kind,
                    (f.line, f.line),
                    f.signature.clone(),
                    None,
                );
                fields
                    .entry((&f.owner, &f.name))
                    .or_default()
                    .push((repo, id));
            }
        }
        if fields.is_empty() {
            return;
        }
        for (repo, rel, facts) in self.facts() {
            let resolvers = facts
                .resolvers
                .iter()
                .filter(|_| self.speaks_graphql(repo, rel));
            let uses = facts.graphql_uses.iter().map(|f| (f, "selected"));
            let all: Vec<_> = uses.chain(resolvers.map(|f| (f, "resolved"))).collect();
            for (f, how) in all {
                match fields
                    .get(&(f.owner.as_str(), f.name.as_str()))
                    .map(Vec::as_slice)
                {
                    Some([(to, id)]) if *to != repo => {
                        if let Some(from) = self.at(repo, rel, f.line) {
                            let proof = format!("{how} at {rel}:{}", f.line);
                            self.connect(from, id.clone(), EdgeKind::Contract, proof);
                        }
                    }
                    Some([_, _, ..]) => self.miss("GraphQL field defined by several schemas"),
                    _ => {}
                }
            }
            for used in &facts.graphql_types {
                let owners = self.repos.iter().enumerate().flat_map(|(r, repo)| {
                    let g = &repo.graph;
                    let nodes = g.by_name(&used.name).iter();
                    nodes
                        .filter(|&&i| g.lang_of(i).id() == "graphql")
                        .filter(|&&i| g.graph()[i].kind != NodeKind::Function)
                        .map(move |&i| (r, i))
                });
                if let Some((to, i)) = single(owners).filter(|(to, _)| *to != repo) {
                    let to = self.id(to, &self.repos[to].graph.graph()[i]);
                    if let Some(from) = self.at(repo, rel, used.line) {
                        let proof = format!("fragment at {rel}:{}", used.line);
                        self.connect(from, to, EdgeKind::Contract, proof);
                    }
                }
            }
        }
    }

    /// Whether the package of `rel` depends on a GraphQL library.
    fn speaks_graphql(&self, repo: usize, rel: &str) -> bool {
        self.repos[repo].facts.iter().any(|(path, rec)| {
            within(rel, directory(path))
                && rec
                    .facts
                    .manifest
                    .iter()
                    .flat_map(|m| &m.deps)
                    .any(|d| d.name.contains("graphql") || d.name.contains("apollo"))
        })
    }

    /// A string literal that leads to a contract file of another repository.
    fn contract_paths(&mut self) {
        let targets: HashMap<_, (usize, &str)> = self
            .facts()
            .filter(|(_, rel, f)| {
                f.openapi.is_some()
                    || f.proto.is_some()
                    || rel.ends_with(".graphql")
                    || rel.ends_with(".gql")
            })
            .filter_map(|(r, rel, _)| {
                Some((self.repos[r].root.join(rel).canonicalize().ok()?, (r, rel)))
            })
            .collect();
        for (repo, rel, facts) in self.facts() {
            for path in facts
                .contract_paths
                .iter()
                .filter(|p| p.name.contains("../"))
            {
                let root = &self.repos[repo].root;
                // Relative to the file, or to a directory a build runs from.
                let mut bases = vec![directory(rel), ""];
                let manifests = self.repos[repo].facts.iter();
                bases.extend(
                    manifests
                        .filter(|(p, rec)| {
                            rec.facts.manifest.is_some() && within(rel, directory(p))
                        })
                        .map(|(p, _)| directory(p)),
                );
                let hits: BTreeSet<&(usize, &str)> = bases
                    .iter()
                    .filter_map(|b| {
                        targets.get(&root.join(b).join(&path.name).canonicalize().ok()?)
                    })
                    .collect();
                if let Some(&&(to, to_rel)) = single(hits.iter()).filter(|h| h.0 != repo) {
                    let to = self.file(to, to_rel);
                    if let Some(from) = self.at(repo, rel, path.line) {
                        let proof = format!("path at {rel}:{}", path.line);
                        self.connect(from, to, EdgeKind::Contract, proof);
                    }
                }
            }
        }
    }
}

/// A global file id as the start of a symbol id: `::` separates the two, so it
/// cannot appear in the path.
pub(super) fn id_path(path: &str) -> String {
    path.replace("::", "%3A%3A")
}

fn directory(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn within(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// `base` + `url` as axios joins them.
fn under(base: &str, url: &str) -> String {
    if base.is_empty() {
        return url.to_owned();
    }
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        url.trim_start_matches('/')
    )
}

/// Local name of what a module exposes as `name`.
fn exported<'a>(facts: &'a Facts, name: &'a str) -> Option<&'a str> {
    match name {
        DEFAULT => facts.default_export.as_deref(),
        STAR => None,
        _ => Some(name),
    }
}

/// Source file behind the subpath `sub` of the npm package described at `to_rel`.
fn subpath_file(g: &CodeGraph, to_rel: &str, provided: &Manifest, sub: &str) -> Option<String> {
    let files = provided.subpath_files(sub);
    let exact = files.iter().filter_map(|f| join_path(to_rel, f));
    let sources = files.iter().flat_map(|f| {
        let stem = strip_js_ext(f.trim_start_matches("./"));
        let stem = strip_index(stem.strip_suffix(".d").unwrap_or(stem));
        let mut stems = vec![stem.to_owned()];
        // `dist/esm/a.js` is built from `src/a.ts` or `a.ts`.
        let mut rest = stem;
        while let Some((dir, inner)) = rest.split_once('/') {
            if !BUILD_DIRS.contains(&dir) {
                break;
            }
            rest = inner;
        }
        if rest != stem {
            stems.extend([format!("src/{rest}"), rest.to_owned()]);
        }
        stems.into_iter().flat_map(move |stem| {
            ["", "/index"].into_iter().flat_map(move |index| {
                let stem = format!("{stem}{index}");
                JS_SOURCES
                    .iter()
                    .filter_map(move |ext| join_path(to_rel, &format!("{stem}.{ext}")))
            })
        })
    });
    exact.chain(sources).find(|f| g.has_file(f))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    User,
    Owner,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Located {
    side: Side,
    node: NodeIndex,
}

/// Resolves types, fields and members across a dependency and its user:
/// names local to each graph stay there, modules of the package cross over.
struct JsTypes<'a> {
    user: &'a CodeGraph,
    owner: &'a CodeGraph,
    npm_module: &'a str,
    entry: Option<&'a str>,
    to_rel: &'a str,
    provided: &'a Manifest,
}

impl<'a> JsTypes<'a> {
    fn graph(&self, side: Side) -> &'a CodeGraph {
        match side {
            Side::User => self.user,
            Side::Owner => self.owner,
        }
    }

    fn dep_file(&self, module: &str) -> Option<String> {
        let sub = module.strip_prefix(self.npm_module)?;
        if sub.is_empty() {
            return self.entry.map(str::to_owned);
        }
        let sub = sub.strip_prefix('/')?;
        subpath_file(self.owner, self.to_rel, self.provided, sub)
    }

    fn resolve_name(
        &self,
        side: Side,
        path: &str,
        name: &str,
        module: Option<&str>,
    ) -> Option<Located> {
        let graph = self.graph(side);
        if let Some(module) = module {
            if let Some(node) = graph.resolve_type_name(path, name, Some(module)) {
                return Some(Located { side, node });
            }
            if side == Side::User {
                let file = self.dep_file(module)?;
                let node = self.owner.exposed(&file, name)?;
                return Some(Located {
                    side: Side::Owner,
                    node,
                });
            }
            None
        } else {
            let node = graph.resolve_type_name(path, name, None)?;
            Some(Located { side, node })
        }
    }

    fn resolve_ft(&self, side: Side, path: &str, ft: &FieldType) -> Option<Located> {
        self.resolve_name(side, path, &ft.name, ft.module.as_deref())
    }

    fn resolve_alias(&self, mut loc: Located) -> Option<Located> {
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(loc) {
                return None;
            }
            let graph = self.graph(loc.side);
            if graph.graph()[loc.node].kind != NodeKind::Type {
                return Some(loc);
            }
            let (path, ft) = graph.alias_of(loc.node)?;
            loc = self.resolve_ft(loc.side, path, ft)?;
        }
    }

    fn find_field(
        &self,
        loc: Located,
        field: &str,
        seen: &mut HashSet<Located>,
    ) -> Option<(Located, String, FieldType)> {
        let loc = self.resolve_alias(loc)?;
        if !seen.insert(loc) {
            return None;
        }
        let graph = self.graph(loc.side);
        if let Some((path, fields)) = graph.fields_of(loc.node) {
            if let Some(ft) = fields.get(field) {
                return Some((loc, path.to_owned(), ft.clone()));
            }
        }
        for (path, target, module) in graph.heritage_of(loc.node) {
            let ft = FieldType {
                name: target,
                module,
            };
            let Some(base) = self.resolve_ft(loc.side, &path, &ft) else {
                continue;
            };
            if let Some(found) = self.find_field(base, field, seen) {
                return Some(found);
            }
        }
        None
    }

    fn find_member(
        &self,
        loc: Located,
        name: &str,
        kind: EdgeKind,
        seen: &mut HashSet<Located>,
    ) -> Option<Located> {
        let loc = self.resolve_alias(loc)?;
        if !seen.insert(loc) {
            return None;
        }
        let graph = self.graph(loc.side);
        if let Some(node) = graph.direct_member(loc.node, name, kind) {
            return Some(Located {
                side: loc.side,
                node,
            });
        }
        for (path, target, module) in graph.heritage_of(loc.node) {
            let ft = FieldType {
                name: target,
                module,
            };
            let Some(base) = self.resolve_ft(loc.side, &path, &ft) else {
                continue;
            };
            if let Some(found) = self.find_member(base, name, kind, seen) {
                return Some(found);
            }
        }
        None
    }

    /// A call on a receiver of a known type, following fields and inherited members.
    fn typed_member(&self, rel: &str, r: &RawRef) -> Option<Located> {
        let hint = r.hint.as_deref()?;
        let loc = self.resolve_name(Side::User, rel, hint, r.module.as_deref())?;
        let mut cur = self.resolve_alias(loc)?;
        for field in &r.via {
            let mut seen = HashSet::new();
            let (at, path, ft) = self.find_field(cur, field, &mut seen)?;
            let next = self.resolve_ft(at.side, &path, &ft)?;
            cur = self.resolve_alias(next)?;
        }
        let mut seen = HashSet::new();
        self.find_member(cur, &r.target, r.kind, &mut seen)
    }

    /// `this.method()` in a local class, which may inherit from the package.
    fn self_member(&self, rel: &str, r: &RawRef) -> Option<Located> {
        let hint = r.hint.as_deref()?;
        if r.module.is_some() {
            return None;
        }
        let loc = self.resolve_name(Side::User, rel, hint, None)?;
        let kind = self.user.graph()[loc.node].kind;
        if !kind.is_type_scope() && kind != NodeKind::Type {
            return None;
        }
        let mut seen = HashSet::new();
        self.find_member(loc, &r.target, r.kind, &mut seen)
    }
}

const JS_SOURCES: [&str; 5] = ["ts", "tsx", "js", "jsx", "mjs"];
const BUILD_DIRS: [&str; 7] = ["dist", "build", "lib", "out", "es", "esm", "cjs"];

/// Usual sources of a package whose manifest points at build output.
fn entry_names(home: &str) -> impl Iterator<Item = String> + '_ {
    ["src/index", "index", "lib/index"]
        .into_iter()
        .flat_map(move |stem| {
            JS_SOURCES
                .into_iter()
                .map(move |ext| join(home, &format!("{stem}.{ext}"))[1..].to_owned())
        })
}

/// A public item of a crate root, defined there or re-exported by it.
fn crate_root_symbol(
    g: &CodeGraph,
    home: &str,
    name: &str,
) -> Option<petgraph::stable_graph::NodeIndex> {
    let root = join(home, "src/lib.rs")[1..].to_owned();
    let sources = join(home, "src")[1..].to_owned();
    let state = g.files.get(&root)?;
    let node = |i: &petgraph::stable_graph::NodeIndex| &g.graph()[*i];
    let public = |i: &petgraph::stable_graph::NodeIndex| node(i).signature.starts_with("pub");
    let own = state.nodes[1..].iter().copied();
    if let Some(i) = single(own.filter(|i| node(i).qualified_name == name && public(i))) {
        return Some(i);
    }
    let export = single(state.exports.iter().filter(|e| e.name == name))?;
    let named = g.by_name(&export.target).iter().copied();
    single(named.filter(|i| {
        let n = node(i);
        public(i) && n.kind != NodeKind::Method && within(&n.path, &sources)
    }))
}

fn file_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// `users` in `users_pb2_grpc`, for names only a Protobuf compiler writes.
fn generated_stem(module: &str) -> Option<&str> {
    [
        "_pb2_grpc",
        "_pb2",
        "_grpc_pb",
        "_pb",
        "_connect",
        "_connectweb",
    ]
    .iter()
    .find_map(|s| module.strip_suffix(s))
    .filter(|s| !s.is_empty())
}

/// Tonic puts `UserServiceClient` in a module named `user_service_client`.
fn own_service_module(module: &str, target: &str) -> bool {
    let Some(stem) = module
        .strip_suffix("_client")
        .or_else(|| module.strip_suffix("_server"))
    else {
        return false;
    };
    let flat = stem.replace('_', "");
    target.to_lowercase().starts_with(&flat)
}

/// Names generated for the client and server sides of a service.
fn is_service_type(name: &str, service: &str) -> bool {
    let trimmed = name
        .strip_prefix("New")
        .or_else(|| name.strip_prefix("Register"))
        .or_else(|| name.strip_prefix("add_"))
        .unwrap_or(name);
    trimmed.strip_prefix(service).is_some_and(|rest| {
        matches!(
            rest,
            "Client" | "Server" | "Stub" | "Servicer" | "Servicer_to_server"
        )
    })
}

/// A router: its file and its key there.
type At<'r> = (&'r str, &'r str);

struct Parent<'r> {
    router: At<'r>,
    prefix: Option<&'r str>,
    replaces: bool,
}

/// Where the routers of one repository are mounted.
/// Routers visited to place one route. Each level mounted twice doubles the
/// paths, and the walk recurses, both at the will of the indexed code.
const MAX_MOUNT_STEPS: usize = 256;

struct Mounts<'r> {
    routers: HashMap<At<'r>, &'r Router>,
    parents: HashMap<At<'r>, Vec<Parent<'r>>>,
    /// Routers a mount might mean, without saying which.
    tainted: HashSet<At<'r>>,
}

impl<'r> Mounts<'r> {
    fn of(linker: &Linker<'r>, repo: usize) -> Self {
        let all: &'r [Repo] = linker.repos;
        let files = &all[repo].facts;
        let mut out = Self {
            routers: HashMap::new(),
            parents: HashMap::new(),
            tainted: HashSet::new(),
        };
        for (rel, rec) in files {
            for r in &rec.facts.routers {
                out.routers.insert((rel, &r.key), r);
            }
        }
        for (rel, rec) in files {
            for m in &rec.facts.mounts {
                let children: BTreeSet<At<'r>> = match &m.child.module {
                    _ if rel.ends_with(".rs") => out.rust_children(rel, &m.child),
                    None => BTreeSet::from([(rel.as_str(), m.child.name.as_str())]),
                    Some(module) => linker
                        .modules(repo, rel, module)
                        .filter_map(|f| Some((f, exported(&files.get(f)?.facts, &m.child.name)?)))
                        .collect(),
                };
                if children.len() > 1 {
                    out.tainted.extend(children);
                    continue;
                }
                for child in children {
                    out.parents.entry(child).or_default().push(Parent {
                        router: (rel, &m.parent),
                        prefix: m.prefix.as_deref(),
                        replaces: m.replaces,
                    });
                }
            }
        }
        out
    }

    /// Functions building a router under this name: in the same file, else in the
    /// module the path names, else anywhere.
    fn rust_children(&self, rel: &'r str, child: &'r Reference) -> BTreeSet<At<'r>> {
        let name = child.name.as_str();
        let owns = |key: &str| {
            key.strip_prefix(name)
                .is_some_and(|k| k.is_empty() || k.starts_with("::"))
        };
        let named = self.routers.keys().filter(|(_, key)| owns(key));
        let all: BTreeSet<At<'r>> = named.map(|(file, _)| (*file, name)).collect();
        let of = |keep: &dyn Fn(&str) -> bool| -> BTreeSet<At<'r>> {
            all.iter().copied().filter(|(file, _)| keep(file)).collect()
        };
        let near = match child.module.as_deref() {
            None => of(&|file| file == rel),
            Some(m) => of(&|file| file_stem(file) == m || file.ends_with(&format!("{m}/mod.rs"))),
        };
        if near.is_empty() { all } else { near }
    }

    /// Full prefixes a router answers under; empty when none is proven.
    fn prefixes(&self, rel: &'r str, key: &'r str) -> BTreeSet<String> {
        let mut steps = MAX_MOUNT_STEPS;
        let found = self.resolve((rel, key), &mut Vec::new(), &mut steps);
        // A walk cut short proves nothing: some answers would be missing.
        if steps == 0 { BTreeSet::new() } else { found }
    }

    fn resolve(&self, at: At<'r>, seen: &mut Vec<At<'r>>, steps: &mut usize) -> BTreeSet<String> {
        if *steps == 0 || self.tainted.contains(&at) || seen.contains(&at) {
            return BTreeSet::new();
        }
        *steps -= 1;
        let router = self.routers.get(&at);
        let own = router.map_or(Some(""), |r| r.prefix.as_deref());
        let Some(parents) = self.parents.get(&at) else {
            let root = router.map_or(at.0.ends_with(".rs"), |r| r.root);
            return match at.1.split_once("::") {
                // A local router ends up in what its function returns or serves.
                Some((function, _)) if root => self.resolve((at.0, function), seen, steps),
                _ if root => own.map(str::to_owned).into_iter().collect(),
                _ => BTreeSet::new(),
            };
        };
        seen.push(at);
        let mut out = BTreeSet::new();
        for p in parents {
            if *steps == 0 {
                break;
            }
            let own = if p.replaces { Some("") } else { own };
            let (Some(prefix), Some(own)) = (p.prefix, own) else {
                continue;
            };
            let below = join(prefix, own);
            // Nested mounts add up, and each route repeats the whole prefix.
            out.extend(
                self.resolve(p.router, seen, steps)
                    .iter()
                    .map(|above| join(above, &below))
                    .filter(|path| path.len() <= MAX_PATH_BYTES),
            );
        }
        seen.pop();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_reach_routes_only_when_proven() {
        let route = |p: &str| route_segments(p);
        let url = |u: &str| url_segments(u).map(|(_, s)| s);
        let hit = |u: &str, p: &str| matches(&url(u).unwrap(), &route(p).unwrap());
        for declared in [
            "/api/users/:id",
            "/api/users/{id}",
            "/api/users/<int:id>",
            "api/users/[id]/",
        ] {
            assert_eq!(hit("/api/users/\0?full=1", declared), Some(2), "{declared}");
            assert_eq!(hit("http://localhost:80/api/users/42", declared), Some(2));
        }
        assert_eq!(hit("/api/users/\0", "/api/users/me"), None);
        assert_eq!(hit("/api/users", "/api/users/{id}"), None);
        for wild in [
            "/files/*",
            "/files/{*rest}",
            "/files/{p:path}",
            "/files/<path:p>",
            "/[...s]",
            "/:a?",
        ] {
            assert_eq!(route(wild), None, "{wild}");
        }
        for unknown in [
            "\0/users",
            "users",
            "https://\0/users",
            "/users-\0",
            "ftp://h/users",
        ] {
            assert_eq!(url(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn mounts_that_multiply_are_given_up() {
        const LAYERS: usize = 40;
        let names: Vec<String> = (0..=LAYERS).map(|i| format!("r{i}")).collect();
        let mut parents: HashMap<At, Vec<Parent>> = HashMap::new();
        for pair in names.windows(2) {
            let child = parents.entry(("app.js", &pair[0])).or_default();
            child.extend(["/a", "/b"].map(|prefix| Parent {
                router: ("app.js", &pair[1]),
                prefix: Some(prefix),
                replaces: true,
            }));
        }
        let mounts = Mounts {
            routers: HashMap::new(),
            parents,
            tainted: HashSet::new(),
        };
        assert!(mounts.prefixes("app.js", "r0").is_empty());
    }

    #[test]
    fn service_names() {
        for name in [
            "UserServiceClient",
            "UserServiceStub",
            "NewUserServiceClient",
            "add_UserServiceServicer_to_server",
        ] {
            assert!(is_service_type(name, "UserService"), "{name}");
        }
        assert!(!is_service_type("UserServiceConfig", "UserService"));
        assert_eq!(generated_stem("users_pb2_grpc"), Some("users"));
        assert_eq!(generated_stem("users"), None);
    }
}
