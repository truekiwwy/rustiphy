# rustiphy implementation plan

Native, deterministic rewrite of Graphify (https://github.com/Graphify-Labs/graphify)
focused on cutting LLM tokens spent exploring a repository.

## Crates and interfaces

```
rustiphy-cli  -> rustiphy-compact -> rustiphy-core
              -> rustiphy-llm     -> rustiphy-core
```

- `rustiphy-core` (done, steps 1-2)
  - `scan(root) -> Scan { files: Vec<FileFacts>, errors }`: `ignore` walk, `rayon` parse, sorted by path.
  - `scan::source_files`, `is_excluded`, `is_indexable`: the same walk rules for full scans and single paths.
  - `extract(path, lang, src) -> FileFacts`: nodes (file node first), contains pairs, unresolved refs.
  - `CodeGraph::build(&[FileFacts])`, `update_file(root, rel)`, `remove_file(rel)` -> `UpdateStats { counts, delta }`.
  - `CodeGraph::communities()`: deterministic Louvain, recomputed only when topology changes.
  - `GraphStore`: redb at `<root>/.rustiphy/index.redb`; `save_full_graph`, `load_graph`, `apply(delta)`.
    Tables: META, FILES (hash, ids, contains, refs), NODES, SEMANTIC_CACHE; bincode values.
- `rustiphy-compact` (done, step 3): `count_tokens` (o200k), `dsl::render` / `render_json`,
  `slice_subgraph(&CodeGraph, &SliceQuery) -> SliceResult`, `skeletonize_file`.
- `rustiphy-llm` (done, step 4): `LlmClient` (OpenAI-compatible, reqwest + rustls, semaphore),
  `enrich(&CodeGraph, root, &GraphStore, &LlmConfig) -> EnrichStats`, `cached_summaries` (no network).
- `rustiphy-cli` (done): `build [--semantic]`, `enrich`, `watch`, `query`, `skeleton`, `bench`,
  `mcp` (resident rmcp stdio server with a live watcher), `view` (embedded viewer).
- `rustiphy-llm`: OpenAI-compatible client (Ollama default), semaphore, redb summary cache keyed by blake3.
- `rustiphy-cli`: clap commands, watch, MCP stdio server (rmcp), viewer HTTP server.

Errors: `thiserror` in libraries, `anyhow` in the CLI only.

## Design decisions

- Node id: `path` for files, `path#qualified_name` for symbols, `~n` suffix on in-file duplicates.
  Ids do not contain line numbers, so they survive edits that only shift code.
- Resolution: a trusted qualifier (a path like `a::b`, `self`/`this`, or a receiver named after
  a local or imported symbol) picks among candidates matching it, else no edge. An untyped
  receiver (`user.save()`) resolves only in directly imported files, and only to a unique match;
  the current file is not searched. Bare names try
  the current file, imported files, then a unique repo-wide free function. Ambiguity is no edge.
- Module paths: in Python and JS/TS a relative import names exactly that file (index and
  `__init__` included), a bare or `@/` path matches any file whose path ends with it.
- A name imported under an alias resolves to the original symbol. Re-exports (`export ... from`,
  `export *`, `pub use`, `__init__.py` imports) are followed to the definition, cycles included.
  A Rust one resolves only the imported name, not its file's methods for untyped receivers.
- Incremental exactness: a file's resolution reads only its own nodes and nodes named by its
  refs. A name index `name -> referring files` gives exactly the files to re-resolve; edges are
  reference-counted per producing file. Tests compare every incremental step with a cold build.
- Louvain walks nodes in id order, so communities do not depend on update history.
- No EDGES table: it was write-only (loading re-resolves refs in milliseconds) and doubled the
  file, since redb grows by doubling: weight-surgeon index 34 MB (JSON) -> 17.4 MB (bincode,
  slim records) -> 9.0 MB (no edge table).
- Slices: candidates ordered by (distance, edge rank calls/types < imports < contains, degree desc,
  id); each node's lines are costed exactly and the final text is re-counted, so the budget holds.
- Skeletons keep focused function bodies byte-for-byte (blank-line collapsing skips them).
- redb runs in `ConcurrencyMode::SingleWriter`: the first process (usually `mcp` or `watch`)
  writes the index, any other opens it read-only, catches up with the disk in memory and never
  writes. `enrich` and `watch` need the write access and refuse to start without it. An existing
  index is opened without a write transaction.
- This mode has no commit without fsync. Medians on Windows: 2 to 5 ms per batch of 1 or 10 files
  instead of under 1 ms, and no measurable change for a whole `rustiphy build` (0.53 s after one
  edit on mistral.rs, before and after).
- Names with 32+ candidates get a lazily built segment index; without it resolution was
  O(refs x candidates) (66 s on 480k nodes, now 5 s).
- AST walk is a single cursor traversal, no recursion, so deeply nested files cannot overflow.
- Files over 2 MiB are skipped and reported.

## Steps

1. Core engine (done): scanner, extractors for Rust, Python, JS, TS/TSX, graph, Louvain, tests.
2. Watch and incremental update (done). Measured on 1000 files: 0.35 ms per body edit,
   2.6 ms when edges change (Louvain included). Cost grows with the edited file's size:
   a 59 KB file takes about 10 ms, mostly tree-sitter parsing.
   - Next: keep recent trees and reparse with `InputEdit` for large files.
3. rustiphy-compact (done). `rustiphy bench` on weight-surgeon (372 files, o200k tokens):
   full graph JSON -> DSL -62.4%, skeleton of the 10 largest files -79.5%,
   `query` depth 2 budget 1500 on 10 hubs -98.5% versus reading the files it touches.
4. rustiphy-llm (done). Node summaries are keyed by the node's blake3 content hash, community
   labels by blake3 of their sorted member ids and hashes; only missing keys reach the model.
   Trivial nodes (files, modules, definitions under 3 lines) are skipped. Offline servers are
   detected by `GET /models` within 1 s and leave the structural index untouched.
   A one-shot `rustiphy query` costs about 150 ms of tiktoken setup and 200 ms of index load and
   reconciliation per process; the slice itself takes milliseconds. Step 5's MCP server keeps
   both warm.
5. MCP and viewer (done).
   - `rustiphy mcp`: graph, store and tokenizer stay resident behind `Arc<RwLock<_>>`; a
     notify watcher (150 ms) applies edits in the background; stdout carries JSON-RPC only.
     Tools: get_architecture_map, get_context_slice, get_file_skeleton (paths confined to the
     repository), find_callers, search_symbols.
   - `rustiphy view`: tiny_http on 127.0.0.1 only, Host header checked against DNS rebinding,
     `crates/rustiphy-cli/assets/viewer.html` embedded with `include_str!`. Deterministic seeded force layout, so
     filtering never moves a node; the slice preview is the same slicer and token count the
     MCP tools return.
   - Semantic cache keys include the model name; `enrich` reconciles the graph with the disk
     before building prompts. `reconcile` and `sync_path` live in core and are shared by
     `watch`, `mcp`, `build`, `enrich` and the read commands.

## Verification gate (every step)

```
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
