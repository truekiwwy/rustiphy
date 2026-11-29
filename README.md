# rustiphy

Token-efficient code graph for AI agents. `rustiphy` indexes a repository with tree-sitter, keeps the graph current as files change, and serves it over MCP so an agent can read the architecture, find callers, and pull a compact slice of code instead of opening whole files.

Supported languages: **Rust**, **Python**, **JavaScript**, **TypeScript**, and **TSX**.

## Why rustiphy? (Benchmarks)

Measured on a real production repository (~400 files, 117 source files, 1,643 symbols, 4,349 edges) using the exact same `o200k` (`tiktoken`) tokenizer, code-only extraction, zero cloud LLM calls:

| Metric | `graphify` 0.9.108 | `rustiphy` 0.1.0 | Speedup / Savings |
| :--- | :--- | :--- | :--- |
| **Full index build** | 11.0 s (8.9 s extract + 2.1 s cluster) | **0.20 s** (166 ms AST parse) | **~55x faster** |
| **No-op incremental check** | 6.0 s (`update`) | **0.07 s** | **~85x faster** |
| **Disk footprint** | 10.3 MB (~120 files) | **4.7 MB** (single `index.redb`) | **2.2x smaller** |
| **Architecture overview** | 5,836 tokens (`GRAPH_REPORT.md`) | **1,187 tokens** (`get_architecture_map`) | **4.9x fewer tokens** |
| **Targeted symbol slice** | 1,859 tokens (truncated: 82/170 nodes) | **1,015 tokens** (complete, untruncated) | **1.8x fewer tokens** |
| **Full serialized graph** | 605,013 tokens (`graph.json`) | **98,434 tokens** | **6.1x fewer tokens** |
| **Index freshness** | Manual `watch` process or git hooks | **Automatic** while MCP server runs | **Zero maintenance** |

On larger workspaces (~370 files, 8,441 symbols, 24,448 edges), full indexing completes in **~0.33 s**, incremental file edits re-index in **0.35 ms to 2.6 ms**, and targeted context slices cut raw file reading costs by **up to 98.9%** (under 1,500 tokens per query).

## Install

### From crates.io (recommended)

```sh
cargo install rustiphy

```

### From GitHub (latest `main`)

```sh
cargo install --git [https://github.com/truekiwwy/rustiphy](https://github.com/truekiwwy/rustiphy)

```

### From local source

```sh
git clone [https://github.com/truekiwwy/rustiphy.git](https://github.com/truekiwwy/rustiphy.git)
cd rustiphy
cargo install --path crates/rustiphy-cli

```

Installing provides two identical binaries in `~/.cargo/bin`: `rustiphy` and `rustify`.

## Agent setup

On first launch of a new version, `rustiphy` automatically registers its MCP server and global skill with every AI coding agent found in your home directory (preserving existing configs):

| Agent | MCP config | Skill |
| --- | --- | --- |
| Claude Code | `~/.claude.json` | `~/.claude/skills` |
| Codex CLI | `~/.codex/config.toml` | `~/.codex/skills` |
| OpenCode | `~/.config/opencode/opencode.json` | `~/.config/opencode/skills` |
| Gemini CLI | `~/.gemini/settings.json` | `~/.gemini/skills` |
| Antigravity | `~/.gemini/antigravity/mcp_config.json` |  |
| Cursor | `~/.cursor/mcp.json` | `~/.cursor/skills` |

Gemini CLI, Antigravity, and Cursor are only configured when their directory already exists. The skill is also written to `~/.agents/skills`.

Run setup manually anytime to inspect or refresh your configuration:

```sh
rustiphy setup

```

Set `RUSTIPHY_NO_AUTO_SETUP=1` to disable automatic setup.

The MCP server exposes `get_architecture_map`, `search_symbols`, `get_context_slice`, `get_file_skeleton`, and `find_callers`.

## Commands

```sh
rustiphy build [PATH]            # create or refresh .rustiphy/index.redb
rustiphy view [PATH]             # explore the force-directed graph in your browser (port 7842)
rustiphy query SYMBOL...         # compact subgraph around symbols, within a token budget
rustiphy skeleton FILE           # file with function bodies stubbed out
rustiphy bench [PATH]             # compare token cost with and without rustiphy
rustiphy enrich [PATH]           # summarize symbols with a local LLM
rustiphy mcp [PATH]              # MCP server over stdio, with a live file watcher
rustiphy watch [PATH]            # keep the index up to date as files change

```

Useful options:

* `query --depth 2 --budget 1500 --direction both|callers|callees --path .`
* `skeleton --focus name1,name2` keeps those function bodies intact.
* `view --port 0 --no-open` picks any free port and does not open a browser.

### Local LLM summaries

`enrich` (or `build --semantic`) queries an OpenAI-compatible local endpoint for one-line symbol summaries, cached by BLAKE3 content hash so unchanged code is never summarized twice (0 cloud tokens). The default target is Ollama at `http://localhost:11434/v1` with `qwen2.5-coder:7b`.

Override with flags or environment variables:

| Flag | Variable |
| --- | --- |
| `--llm-url` | `RUSTIPHY_LLM_URL` |
| `--llm-model` | `RUSTIPHY_LLM_MODEL` |
|  | `RUSTIPHY_LLM_API_KEY` |

`--concurrency` sets how many requests run at once (default `4`).

## Workspace

| Crate | Role |
| --- | --- |
| `rustiphy-core` | AST extraction, code graph, `redb` storage, watcher |
| `rustiphy-compact` | Token budgets, compact DSL, graph slicer, AST skeletons |
| `rustiphy-llm` | Local LLM summaries cached by content hash |
| `rustiphy` | CLI, MCP server, multi-agent setup, and web viewer |

## License

MIT
'@ | Set-Content -Encoding utf8 README.md

git add README.md
git commit -m "docs: add benchmark metrics and installation options to README"
git push

```

```
