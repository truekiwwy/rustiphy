# rustiphy

Token-efficient code graph for AI agents. rustiphy indexes a repository with tree-sitter,
keeps the graph current as files change, and serves it over MCP so an agent can read the
architecture, find callers and pull a compact slice of code instead of opening whole files.

Supported languages: Rust, Python, JavaScript, TypeScript and TSX.

## Install

```sh
cargo install rustiphy
```

This installs two identical commands, `rustiphy` and `rustify`.

## Agent setup

On first launch of a new version, rustiphy registers its MCP server and its skill with every
AI agent it finds in your home directory:

| Agent       | MCP config                              | Skill                       |
|-------------|-----------------------------------------|-----------------------------|
| Claude Code | `~/.claude.json`                        | `~/.claude/skills`          |
| Codex CLI   | `~/.codex/config.toml`                  | `~/.codex/skills`           |
| OpenCode    | `~/.config/opencode/opencode.json`      | `~/.config/opencode/skills` |
| Gemini CLI  | `~/.gemini/settings.json`               | `~/.gemini/skills`          |
| Antigravity | `~/.gemini/antigravity/mcp_config.json` |                             |
| Cursor      | `~/.cursor/mcp.json`                    | `~/.cursor/skills`          |

Existing entries in those files are kept. Gemini CLI, Antigravity and Cursor are only
configured when their directory already exists. The skill is also written to
`~/.agents/skills`.

Run it by hand to see what changed:

```sh
rustiphy setup
```

Set `RUSTIPHY_NO_AUTO_SETUP=1` to turn off the automatic setup.

The MCP server exposes `get_architecture_map`, `search_symbols`, `get_context_slice`,
`get_file_skeleton` and `find_callers`.

## Commands

```sh
rustiphy build [PATH]            # create or refresh .rustiphy/index.redb
rustiphy view [PATH]             # explore the graph in a local web page (port 7842)
rustiphy query SYMBOL...         # compact subgraph around symbols, within a token budget
rustiphy skeleton FILE           # file with function bodies stubbed out
rustiphy bench [PATH]            # token cost with and without rustiphy
rustiphy enrich [PATH]           # summarize symbols with a local LLM
rustiphy mcp [PATH]              # MCP server over stdio, with a live watcher
rustiphy watch [PATH]            # keep the index up to date as files change
```

Useful options:

- `query --depth 2 --budget 1500 --direction both|callers|callees --path .`
- `skeleton --focus name1,name2` keeps those function bodies intact.
- `view --port 0 --no-open` picks any free port and does not open a browser.

### Local LLM summaries

`enrich` (or `build --semantic`) asks an OpenAI-compatible server for one-line symbol
summaries, cached by content hash so unchanged code is never summarized twice. The default
target is Ollama at `http://localhost:11434/v1` with `qwen2.5-coder:7b`.

Override with flags or environment variables:

| Flag          | Variable               |
|---------------|------------------------|
| `--llm-url`   | `RUSTIPHY_LLM_URL`     |
| `--llm-model` | `RUSTIPHY_LLM_MODEL`   |
|               | `RUSTIPHY_LLM_API_KEY` |

`--concurrency` sets how many requests run at once (default 4).

## Workspace

| Crate              | Role                                                    |
|--------------------|---------------------------------------------------------|
| `rustiphy-core`    | AST extraction, code graph, storage, file watcher       |
| `rustiphy-compact` | Token budgets, compact DSL, graph slicer, AST skeletons |
| `rustiphy-llm`     | Local LLM summaries cached by content hash              |
| `rustiphy`         | CLI, MCP server and web viewer                          |

## License

MIT
