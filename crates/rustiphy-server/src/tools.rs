//! The MCP tools, shared by the stdio server of the CLI and the HTTP server.
//! They answer from a [`View`] alone and know nothing of users or watchers.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use petgraph::stable_graph::NodeIndex;
use regex::Regex;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::{ErrorData as McpError, ServerHandler, schemars, tool, tool_handler, tool_router};
use rustiphy_compact::dsl::{Summaries, kind_label};
use rustiphy_compact::map::{SearchFilter, architecture_map, search_symbols};
use rustiphy_compact::{
    SliceQuery, TraversalDirection, skeletonize_with, slice_subgraph, truncate_to_budget,
};
use rustiphy_core::scan::read_source;
use rustiphy_core::workspace::{global_id, restrict};
use rustiphy_core::{CodeGraph, LanguageRegistry, Node, Workspace};
use rustiphy_llm::cached_summaries;
use serde::Deserialize;
use serde_json::Value;

use crate::files;

/// Upper bounds on what one call may ask for, so no answer floods an agent's context.
const MAX_DEPTH: usize = 6;
const MAX_ROWS: usize = 100;
const MAX_BUDGET: usize = 8000;
const DEFAULT_SOURCE_LINES: usize = 200;
const MAX_SOURCE_LINES: usize = 1000;
/// Below this not even the headers fit.
const MIN_BUDGET: usize = 100;
/// Each symbol of a slice scans the whole graph, as does each word of a search.
const MAX_SEEDS: usize = 32;
const MAX_QUERY_BYTES: usize = 500;

fn budget(asked: Option<usize>, default: usize) -> usize {
    asked.unwrap_or(default).clamp(MIN_BUDGET, MAX_BUDGET)
}

/// Average on real code, low rather than high.
const TOKENS_PER_LINE: u64 = 10;

enum Roots {
    One(PathBuf),
    /// Repository id to its folder, for a graph whose paths read `repo:path`.
    Many(BTreeMap<String, PathBuf>),
}

/// Everything the tools answer from.
pub struct View {
    pub name: String,
    pub graph: CodeGraph,
    pub summaries: Summaries,
    roots: Roots,
}

impl View {
    pub fn of_repo(name: String, root: &Path, graph: CodeGraph, summaries: Summaries) -> Self {
        Self {
            name,
            graph,
            summaries,
            roots: Roots::One(root.to_path_buf()),
        }
    }

    pub fn of_workspace(ws: &Workspace) -> Self {
        let (graph, summaries) = federate(ws);
        let roots = ws.repos.iter().map(|r| (r.id.clone(), r.root.clone()));
        Self {
            name: ws.config.name().to_owned(),
            graph,
            summaries,
            roots: Roots::Many(roots.collect()),
        }
    }

    /// The same workspace as if `repos` were its only repositories.
    pub fn restricted(&self, repos: &BTreeSet<String>) -> Self {
        let graph = restrict(&self.graph, repos);
        let labels: HashSet<u32> = graph.communities().values().copied().collect();
        let mut summaries = self.summaries.clone();
        summaries.nodes.retain(|id, _| graph.index_of(id).is_some());
        summaries.communities.retain(|c, _| labels.contains(c));
        let roots = self.repos().filter(|(id, _)| repos.contains(*id));
        Self {
            name: self.name.clone(),
            summaries,
            roots: Roots::Many(roots.map(|(id, r)| (id.clone(), r.clone())).collect()),
            graph,
        }
    }

    /// Repositories of a workspace; empty for a single one.
    pub fn repos(&self) -> impl Iterator<Item = (&String, &PathBuf)> {
        match &self.roots {
            Roots::One(_) => None,
            Roots::Many(roots) => Some(roots.iter()),
        }
        .into_iter()
        .flatten()
    }

    fn repo_ids(&self) -> String {
        let ids: Vec<&str> = self.repos().map(|(id, _)| id.as_str()).collect();
        ids.join(", ")
    }

    /// Folders the file tools may walk, each with the prefix of its paths.
    fn targets(&self, repo: Option<&str>) -> Result<Vec<(String, PathBuf)>, String> {
        match (&self.roots, repo) {
            (Roots::One(root), None) => Ok(vec![(String::new(), root.clone())]),
            (Roots::One(_), Some(_)) => {
                Err("this graph holds a single repository; drop repo".to_owned())
            }
            (Roots::Many(roots), _) => {
                let targets: Vec<_> = roots
                    .iter()
                    .filter(|(id, _)| repo.is_none_or(|r| r == id.as_str()))
                    .map(|(id, root)| (format!("{id}:"), root.clone()))
                    .collect();
                if targets.is_empty() {
                    return Err(format!("unknown repo; use one of {}", self.repo_ids()));
                }
                Ok(targets)
            }
        }
    }

    /// Rough size of the files a tool call names: what an agent would have
    /// read without the tool.
    pub fn named_file_tokens(&self, arguments: &serde_json::Map<String, Value>) -> u64 {
        let one = ["file", "symbol"].iter().filter_map(|k| arguments.get(*k));
        let many = arguments.get("symbols").and_then(Value::as_array);
        let files: HashSet<String> = one
            .chain(many.into_iter().flatten())
            .filter_map(Value::as_str)
            .filter_map(|name| Some(resolve_symbol(&self.graph, name).ok()?.path))
            .collect();
        let lines = |path: &String| {
            let ix = self.graph.index_of(path)?;
            Some(u64::from(self.graph.graph()[ix].end_line))
        };
        files.iter().filter_map(lines).sum::<u64>() * TOKENS_PER_LINE
    }

    /// Root and root-relative path behind a path of the graph.
    fn locate(&self, path: &str) -> Result<(PathBuf, String), String> {
        let roots = match &self.roots {
            Roots::One(root) => return Ok((root.clone(), path.to_owned())),
            Roots::Many(roots) => roots,
        };
        path.split_once(':')
            .and_then(|(id, rel)| Some((roots.get(id)?.clone(), rel.to_owned())))
            .ok_or_else(|| {
                format!(
                    "{path} names no repository; write repo:path with one of {}",
                    self.repo_ids()
                )
            })
    }
}

/// The joined graph, with the summaries of each repository under global ids.
fn federate(ws: &Workspace) -> (CodeGraph, Summaries) {
    let joined = ws.federate();
    let mut all = Summaries::default();
    for (repo, offset) in ws.repos.iter().zip(&joined.community_offsets) {
        let own = match cached_summaries(&repo.graph, &repo.store) {
            Ok(own) => own,
            Err(e) => {
                eprintln!("[workspace] {}: cannot read summaries: {e}", repo.id);
                continue;
            }
        };
        all.nodes
            .extend(own.nodes.into_iter().filter_map(|(id, text)| {
                let ix = repo.graph.index_of(&id)?;
                Some((global_id(&repo.id, &repo.graph.graph()[ix]), text))
            }));
        all.communities.extend(
            own.communities
                .into_iter()
                .map(|(c, text)| (c + offset, text)),
        );
    }
    (joined.graph, all)
}

#[derive(Clone)]
pub struct RustiphyMcp {
    view: Arc<RwLock<View>>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct MapParams {
    #[schemars(description = "Largest communities to list (default 20, at most 100)")]
    max_communities: Option<usize>,
    #[schemars(description = "Hard cap on output tokens (default 900)")]
    token_budget: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SliceParams {
    #[schemars(
        description = "Symbol names, qualified names (Foo::bar), node ids or file paths, at most 32"
    )]
    symbols: Vec<String>,
    #[schemars(description = "Hops from the symbols (default 2, at most 6)")]
    depth: Option<usize>,
    #[schemars(description = "Hard cap on output tokens (default 900)")]
    token_budget: Option<usize>,
    #[schemars(description = "both (default), callers or callees")]
    direction: Option<String>,
    #[schemars(description = "Full row per node and edge, with communities (default false)")]
    verbose: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SkeletonParams {
    #[schemars(description = "File path relative to the repository root")]
    file: String,
    #[schemars(description = "Functions whose bodies stay intact: bar, or Foo::bar for one type")]
    focus_symbols: Option<Vec<String>>,
    #[schemars(description = "Hard cap on output tokens (default 3000)")]
    token_budget: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SourceParams {
    #[schemars(description = "Node id, qualified name (Foo::bar) or unique short name")]
    symbol: String,
    #[schemars(description = "Maximum source lines to return (default 200, at most 1000)")]
    max_lines: Option<usize>,
    #[schemars(description = "Hard cap on output tokens (default 3000)")]
    token_budget: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CallersParams {
    #[schemars(description = "Symbol whose callers, importers and containers you need")]
    symbol: String,
    #[schemars(description = "Hops upstream (default 2, at most 6)")]
    depth: Option<usize>,
    #[schemars(description = "Hard cap on output tokens (default 700)")]
    token_budget: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchParams {
    #[schemars(
        description = "Case-insensitive words, all matched against names, qualified names and signatures"
    )]
    query: String,
    #[schemars(
        description = "Only this kind: fn, method, struct, class, enum, trait, iface, type, const, macro, mod, file"
    )]
    kind: Option<String>,
    #[schemars(description = "Maximum rows (default 20, at most 100)")]
    limit: Option<usize>,
    #[schemars(description = "Only files under this path prefix, such as crates/core/")]
    path: Option<String>,
    #[schemars(description = "Only this language or extension: rust, python, ts, go, cs")]
    lang: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CodeSearchParams {
    #[schemars(description = "Regular expression, case-sensitive unless it starts with (?i)")]
    query: String,
    #[schemars(description = "Only this repository of a workspace")]
    repo: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListParams {
    #[schemars(description = "Gitignore-style filter such as *.rs or src/**/*.ts")]
    glob: Option<String>,
    #[schemars(description = "Folder levels to descend, 1 for the top level only")]
    max_depth: Option<usize>,
    #[schemars(description = "Only this repository of a workspace")]
    repo: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadParams {
    #[schemars(description = "File path relative to the repository root")]
    file: String,
    #[schemars(description = "First line, from 1")]
    start: usize,
    #[schemars(description = "Last line, included")]
    end: usize,
    #[schemars(description = "Prefix each line with its number (default false)")]
    line_numbers: Option<bool>,
}

/// The text, then what was left out of it, if anything.
fn answer(text: String, note: Option<String>) -> Result<CallToolResult, McpError> {
    let blocks = std::iter::once(text).chain(note);
    Ok(CallToolResult::success(
        blocks.map(ContentBlock::text).collect(),
    ))
}

/// Walking a repository would stall the other requests of an async worker.
async fn blocking(
    work: impl FnOnce() -> (String, Option<String>) + Send + 'static,
) -> Result<CallToolResult, McpError> {
    let (text, note) = tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    answer(text, note)
}

fn ok(text: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn fail(text: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
}

/// Removes what every session pays for and no agent uses: `$schema` names the
/// default dialect of MCP, and the parameters are already checked on arrival.
fn slim(schema: &mut serde_json::Map<String, Value>) {
    schema.remove("$schema");
    let properties = schema.get_mut("properties").and_then(Value::as_object_mut);
    for property in properties.into_iter().flat_map(|p| p.values_mut()) {
        if let Some(property) = property.as_object_mut() {
            property.remove("format");
            property.remove("minimum");
        }
    }
}

#[tool_router]
impl RustiphyMcp {
    pub fn new(view: Arc<RwLock<View>>) -> Self {
        Self {
            view,
            tool_router: Self::router(),
        }
    }

    pub fn tools() -> Vec<Tool> {
        Self::router().list_all()
    }

    fn router() -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        for route in router.map.values_mut() {
            slim(Arc::make_mut(&mut route.attr.input_schema));
        }
        router
    }

    fn read(&self) -> RwLockReadGuard<'_, View> {
        self.view.read().unwrap_or_else(|e| e.into_inner())
    }

    fn slice(
        &self,
        seeds: Vec<String>,
        max_depth: usize,
        token_budget: usize,
        direction: TraversalDirection,
        verbose: bool,
    ) -> Result<CallToolResult, McpError> {
        if seeds.is_empty() || seeds.iter().any(|s| s.trim().is_empty()) {
            return fail("name at least one symbol, and no empty ones".to_owned());
        }
        if seeds.len() > MAX_SEEDS {
            return fail(format!("name at most {MAX_SEEDS} symbols per call"));
        }
        let s = self.read();
        let r = slice_subgraph(
            &s.graph,
            &SliceQuery {
                seeds,
                max_depth: max_depth.min(MAX_DEPTH),
                token_budget,
                direction,
                repo: s.name.clone(),
                verbose,
                summaries: s.summaries.clone(),
            },
        );
        let mut notes = r.ambiguous;
        if !r.unresolved.is_empty() {
            notes.push(format!(
                "no symbol matches {}; try search_symbols",
                r.unresolved.join(", ")
            ));
        }
        if r.seeds.is_empty() {
            return fail(notes.join("\n"));
        }
        let blocks = std::iter::once(r.dsl).chain(notes);
        Ok(CallToolResult::success(
            blocks.map(ContentBlock::text).collect(),
        ))
    }

    #[tool(
        description = "Start here. Repository map: largest communities, then most connected symbols."
    )]
    async fn get_architecture_map(
        &self,
        Parameters(p): Parameters<MapParams>,
    ) -> Result<CallToolResult, McpError> {
        let s = self.read();
        ok(architecture_map(
            &s.graph,
            &s.summaries,
            &s.name,
            p.max_communities.unwrap_or(20).min(MAX_ROWS),
            budget(p.token_budget, 900),
        ))
    }

    #[tool(
        description = "Signatures, file:line and links around symbols, within token_budget. Use instead of opening files."
    )]
    async fn get_context_slice(
        &self,
        Parameters(p): Parameters<SliceParams>,
    ) -> Result<CallToolResult, McpError> {
        let direction = match p.direction.as_deref().unwrap_or("both") {
            "both" => TraversalDirection::Both,
            "callers" => TraversalDirection::Callers,
            "callees" => TraversalDirection::Callees,
            other => {
                return fail(format!(
                    "direction must be both, callers or callees, not {other}"
                ));
            }
        };
        self.slice(
            p.symbols,
            p.depth.unwrap_or(2),
            budget(p.token_budget, 900),
            direction,
            p.verbose.unwrap_or(false),
        )
    }

    #[tool(
        description = "A file with function bodies stubbed, except focus_symbols. Use instead of reading the file."
    )]
    async fn get_file_skeleton(
        &self,
        Parameters(p): Parameters<SkeletonParams>,
    ) -> Result<CallToolResult, McpError> {
        let (root, file) = match self.read().locate(&p.file) {
            Ok(found) => found,
            Err(msg) => return fail(msg),
        };
        let Some(abs) = inside(&root, &file) else {
            return fail(format!("{} is not a file inside the repository", p.file));
        };
        let registry = match LanguageRegistry::load(&root) {
            Ok(r) => r,
            Err(e) => return fail(e.to_string()),
        };
        let src = match read_source(&abs) {
            Ok(src) => src,
            Err(e) => return fail(e.to_string()),
        };
        let lang = registry.detect(&file.replace('\\', "/"), &src);
        let Some(lang) = lang.filter(|_| registry.is_candidate(&file)) else {
            return fail(format!("unsupported file type: {}", p.file));
        };
        match skeletonize_with(&registry, &src, lang, &p.focus_symbols.unwrap_or_default()) {
            Ok(r) => {
                let (code, omitted) = truncate_to_budget(&r.code, budget(p.token_budget, 3000));
                let mut note = format!(
                    "[skeleton] {}: {} -> {} tokens (-{:.1}%)",
                    p.file, r.original_tokens, r.skeleton_tokens, r.reduction_pct
                );
                if omitted > 0 {
                    note.push_str(&format!(
                        "; {omitted} lines cut by token_budget, raise it or use get_context_slice"
                    ));
                }
                Ok(CallToolResult::success(vec![
                    ContentBlock::text(code),
                    ContentBlock::text(note),
                ]))
            }
            Err(e) => fail(e.to_string()),
        }
    }

    #[tool(
        description = "Exact source lines of one symbol, by node id, qualified name or unique name. Use instead of reading the file."
    )]
    async fn get_symbol_source(
        &self,
        Parameters(p): Parameters<SourceParams>,
    ) -> Result<CallToolResult, McpError> {
        let located = {
            let s = self.read();
            resolve_symbol(&s.graph, &p.symbol).and_then(|node| Ok((s.locate(&node.path)?, node)))
        };
        let ((root, rel), node) = match located {
            Ok(found) => found,
            Err(msg) => return fail(msg),
        };
        let Some(abs) = inside(&root, &rel) else {
            return fail(format!("{} is not a file inside the repository", node.path));
        };
        let src = match read_source(&abs) {
            Ok(src) => src,
            Err(e) => return fail(e.to_string()),
        };
        let lines: Vec<&str> = src.lines().collect();
        let start = node.start_line.max(1) as usize - 1;
        let end = (node.end_line as usize).min(lines.len());
        if start >= end || start >= lines.len() {
            return fail(format!(
                "{}: lines {}-{} are outside the file on disk ({} lines)",
                node.path,
                node.start_line,
                node.end_line,
                lines.len()
            ));
        }
        let total = end - start;
        let max_lines = p
            .max_lines
            .unwrap_or(DEFAULT_SOURCE_LINES)
            .clamp(1, MAX_SOURCE_LINES);
        let kept = total.min(max_lines);
        let joined = lines[start..start + kept].join("\n");
        let (code, token_cut) = truncate_to_budget(&joined, budget(p.token_budget, 3000));
        let mut note = format!(
            "[source] {}:{}-{} ({}, {} lines)",
            node.path,
            start + 1,
            end,
            kind_label(node.kind),
            total
        );
        if kept < total {
            note.push_str(&format!(
                "; truncated to {kept} of {total} lines by max_lines, raise it or use get_file_skeleton"
            ));
        }
        if token_cut > 0 {
            note.push_str(&format!(
                "; {token_cut} lines cut by token_budget, raise it or use get_file_skeleton"
            ));
        }
        Ok(CallToolResult::success(vec![
            ContentBlock::text(code),
            ContentBlock::text(note),
        ]))
    }

    #[tool(
        description = "Who calls, uses, imports or contains a symbol. Run before changing a signature or deleting code. Can miss callers outside Rust, Python, JavaScript and TypeScript."
    )]
    async fn find_callers(
        &self,
        Parameters(p): Parameters<CallersParams>,
    ) -> Result<CallToolResult, McpError> {
        self.slice(
            vec![p.symbol],
            p.depth.unwrap_or(2),
            budget(p.token_budget, 700),
            TraversalDirection::Callers,
            false,
        )
    }

    #[tool(
        description = "Find symbols by name or signature text. One row per match: id|kind|lines|sig."
    )]
    async fn search_symbols(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.query.trim().is_empty() {
            return fail("query is empty; use get_architecture_map for an overview".to_owned());
        }
        if p.query.len() > MAX_QUERY_BYTES {
            return fail(format!("query is longer than {MAX_QUERY_BYTES} bytes"));
        }
        let s = self.read();
        ok(search_symbols(
            &s.graph,
            &p.query,
            SearchFilter {
                kind: p.kind.as_deref(),
                path: p.path.as_deref(),
                lang: p.lang.as_deref(),
            },
            p.limit.unwrap_or(20).min(MAX_ROWS),
        ))
    }

    #[tool(
        description = "Grep the repository text (regex), gitignore-aware: path:line: content, at most 50 matches. For names and signatures use search_symbols."
    )]
    async fn search_code(
        &self,
        Parameters(p): Parameters<CodeSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if p.query.is_empty() || p.query.len() > MAX_QUERY_BYTES {
            return fail(format!("query must hold 1 to {MAX_QUERY_BYTES} bytes"));
        }
        let pattern = match Regex::new(&p.query) {
            Ok(pattern) => pattern,
            Err(e) => return fail(format!("invalid regex, escape literal symbols: {e}")),
        };
        let targets = match self.read().targets(p.repo.as_deref()) {
            Ok(targets) => targets,
            Err(msg) => return fail(msg),
        };
        blocking(move || files::search(&targets, &pattern)).await
    }

    #[tool(
        description = "List files, gitignore-aware, one path per line, at most 200. Use instead of ls or find."
    )]
    async fn list_files(
        &self,
        Parameters(p): Parameters<ListParams>,
    ) -> Result<CallToolResult, McpError> {
        let glob = match p.glob.as_deref().map(files::glob).transpose() {
            Ok(glob) => glob,
            Err(msg) => return fail(msg),
        };
        let targets = match self.read().targets(p.repo.as_deref()) {
            Ok(targets) => targets,
            Err(msg) => return fail(msg),
        };
        blocking(move || files::list(&targets, glob.as_ref(), p.max_depth)).await
    }

    #[tool(
        description = "Read lines start to end of one file. Use for text that is not a symbol; otherwise get_symbol_source."
    )]
    async fn read_slice(
        &self,
        Parameters(p): Parameters<ReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let (root, file) = match self.read().locate(&p.file) {
            Ok(found) => found,
            Err(msg) => return fail(msg),
        };
        match files::read(
            &root,
            &file,
            p.start,
            p.end,
            p.line_numbers.unwrap_or(false),
        ) {
            Ok((text, note)) => answer(text, note),
            Err(msg) => fail(msg),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RustiphyMcp {
    fn get_info(&self) -> ServerConfig {
        let mut instructions =
            "Code graph of this repository, kept current as files change. Start with \
             get_architecture_map, locate code with search_symbols, read it with \
             get_symbol_source, get_context_slice or get_file_skeleton instead of whole \
             files, and run find_callers before changing a signature. For plain text use \
             search_code, list_files and read_slice."
                .to_owned();
        let view = self.read();
        if view.repos().next().is_some() {
            instructions.push_str(&format!(
                " This is a workspace of several repositories ({}): paths read repo:path, ids \
                 repo:path::symbol, HTTP routes repo:path::GET /x. Edges package_dep, contract \
                 and http_call cross repositories.",
                view.repo_ids()
            ));
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rustiphy", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }
}

/// Exact id first, then qualified name, then unique short name. Ambiguous names
/// come back as a list of ids so the caller can pick one.
fn resolve_symbol(g: &CodeGraph, symbol: &str) -> Result<Node, String> {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err("symbol is empty; pass a node id, qualified name or short name".to_owned());
    }
    if let Some(ix) = g.index_of(symbol) {
        return Ok(g.graph()[ix].clone());
    }
    let graph = g.graph();
    let last = symbol.rsplit("::").next().unwrap_or(symbol);
    let last = last.rsplit('.').next().unwrap_or(last);
    let qualified: Vec<NodeIndex> = g
        .by_name(last)
        .iter()
        .copied()
        .filter(|&ix| graph[ix].qualified_name == symbol)
        .collect();
    let candidates = if qualified.is_empty() {
        g.by_name(symbol).to_vec()
    } else {
        qualified
    };
    match candidates.as_slice() {
        [] => Err(format!("no symbol matches {symbol}; try search_symbols")),
        [ix] => Ok(graph[*ix].clone()),
        many => {
            let mut msg = format!(
                "symbol {symbol} is ambiguous ({} candidates); pass an exact id:\n",
                many.len()
            );
            for ix in many.iter().take(MAX_ROWS) {
                let n = &graph[*ix];
                msg.push_str(&format!(
                    "{}|{}|{}:{}-{}\n",
                    n.id,
                    kind_label(n.kind),
                    n.path,
                    n.start_line,
                    n.end_line
                ));
            }
            if many.len() > MAX_ROWS {
                msg.push_str(&format!("... and {} more\n", many.len() - MAX_ROWS));
            }
            Err(msg)
        }
    }
}

/// `file` resolved under `root`, refusing anything that escapes it.
fn inside(root: &Path, file: &str) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let abs = root.join(file).canonicalize().ok()?;
    (abs.starts_with(&root) && abs.is_file()).then_some(abs)
}
