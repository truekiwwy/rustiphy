# rustiphy implementation plan

Native, deterministic rewrite of Graphify (https://github.com/Graphify-Labs/graphify)
focused on cutting LLM tokens spent exploring a repository.

## Crates and interfaces

```
rustiphy-cli  -> rustiphy-compact -> rustiphy-core
              -> rustiphy-llm     -> rustiphy-core
```

- `rustiphy-core` (done, step 1)
  - `scan(root) -> Scan { files: Vec<FileFacts>, errors }`: `ignore` walk, `rayon` parse, sorted by path.
  - `scan::load(rel, abs, lang) -> FileFacts`: single-file path, reused by watch.
  - `extract(path, lang, src) -> FileFacts`: nodes (file node first), contains pairs, unresolved refs.
  - `CodeGraph::build(&[FileFacts])`: `StableDiGraph<Node, EdgeKind>`, id and name indexes.
  - `communities(&CodeGraph) -> HashMap<NodeIndex, u32>`: deterministic Louvain.
- `rustiphy-compact`: DSL serializer, token-budgeted BFS slice, AST skeletonizer, tiktoken counter.
- `rustiphy-llm`: OpenAI-compatible client (Ollama default), semaphore, redb summary cache keyed by blake3.
- `rustiphy-cli`: clap commands, watch, MCP stdio server (rmcp), viewer HTTP server.

Errors: `thiserror` in libraries, `anyhow` in the CLI only.

## Design decisions

- Node id: `path` for files, `path#qualified_name` for symbols, `~n` suffix on in-file duplicates.
  Ids do not contain line numbers, so they survive edits that only shift code.
- Resolution order: receiver/module hint, then same file, then unique match in the repo.
  Ambiguous names produce no edge (precision over recall). A hint naming a known module
  that lacks the target also produces no edge (`os.path.join` never links to a local `join`).
- Names with 32+ candidates get a lazily built segment index; without it resolution was
  O(refs x candidates) (66 s on 480k nodes, now 5 s).
- AST walk uses an explicit stack, so minified or deeply nested files cannot overflow.
- Files over 2 MiB are skipped and reported.

## Steps

1. Core engine (done): scanner, extractors for Rust, Python, JS, TS/TSX, graph, Louvain, tests.
2. Watch and incremental update
   - Persist `FileFacts` per file in redb keyed by file blake3; `build` skips unchanged files.
   - `CodeGraph::update_file(FileFacts)`: diff node hashes and lines by id, add/remove/update nodes,
     re-resolve refs of the file and refs elsewhere whose target name was added or removed.
   - `rustiphy watch` with notify-debouncer-mini; test target under 5 ms per file.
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
