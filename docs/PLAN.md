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
  - `GraphStore`: redb at `<root>/.rustiphy/index.redb`; `save_full_graph`, `load_graph`, `apply(delta)`, `flush`.
- `rustiphy-cli` (watch done): `rustiphy watch [path]`.
- `rustiphy-compact`: DSL serializer, token-budgeted BFS slice, AST skeletonizer, tiktoken counter.
- `rustiphy-llm`: OpenAI-compatible client (Ollama default), semaphore, redb summary cache keyed by blake3.
- `rustiphy-cli`: clap commands, watch, MCP stdio server (rmcp), viewer HTTP server.

Errors: `thiserror` in libraries, `anyhow` in the CLI only.

## Design decisions

- Node id: `path` for files, `path#qualified_name` for symbols, `~n` suffix on in-file duplicates.
  Ids do not contain line numbers, so they survive edits that only shift code.
- Resolution: a trusted qualifier (a path like `a::b`, `self`/`this`, or a receiver named after
  a local or imported symbol) picks among candidates matching it, else no edge. An untyped
  receiver (`user.save()`) resolves only in the current file or imported files. Bare names try
  the current file, imported files, then a unique repo-wide free function. Ambiguity is no edge.
- Incremental exactness: a file's resolution reads only its own nodes and nodes named by its
  refs. A name index `name -> referring files` gives exactly the files to re-resolve; edges are
  reference-counted per producing file. Tests compare every incremental step with a cold build.
- Louvain walks nodes in id order, so communities do not depend on update history.
- redb deltas commit with `Durability::Eventual` (no fsync): startup re-hashes every file, so a
  lost commit is repaired. `flush` on Ctrl+C makes everything durable.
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
3. rustiphy-compact
   - DSL: `# NODES (id|kind|loc|sig)` / `# EDGES` with short numeric ids per output.
   - Slice: BFS from seeds, depth and token budget (tiktoken cl100k), truncated count reported.
   - Skeleton: keep imports, types, signatures, docstrings; replace non-focused bodies with `{ /* ... */ }`.
   - Bench: raw file tokens vs Graphify-style JSON vs DSL.
4. rustiphy-llm: one-sentence summaries per node or community, only for hashes missing in redb;
   every command works with no LLM reachable.
5. CLI: `build`, `watch`, `query`, `skeleton`, `bench`, `mcp` (get_architecture_map,
   get_context_slice, get_file_skeleton, find_callers, search_symbols), `view` on 127.0.0.1.

## Verification gate (every step)

```
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
