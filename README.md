<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/banner-dark.svg">
    <img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/banner-light.svg" width="1200" alt="rustiphy. One live code graph. Every repo, every agent.">
  </picture>
</p>
<p align="center">
  <a href="https://github.com/truekiwwy/rustiphy/blob/main/LICENSE"><img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/badge-license.svg" height="28" alt="License: MIT"></a>
  <a href="#languages"><img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/badge-languages.svg" height="28" alt="Languages: 24+"></a>
  <img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/badge-no-llm.svg" height="28" alt="No LLM needed">
  <a href="#agent-setup"><img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/badge-mcp.svg" height="28" alt="MCP server"></a>
  <a href="https://rustiphy.xyz/"><img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/badge-website.svg" height="28" alt="Website: rustiphy.xyz"></a>
</p>

# rustiphy

rustiphy is a multi-repo code graph for coding agents. It traces callers across packages, contracts and HTTP calls, where `grep` is not enough, and answers over MCP within a token budget. For a team, a shared server updates the graph on each push: run it yourself without limits, or join the hosted pilot. The CLI and the server are MIT licensed.

It only reads: no edit, no rename, no pull request review, no search by meaning, no docs or media. It is tested on Windows and Linux, not on macOS. It began as a native Rust rewrite of [graphify](https://github.com/Graphify-Labs/graphify).

Official site: <https://rustiphy.xyz/>. The name is spelled with "ph": rustiphy is unrelated to the `rustify` HTTP crate, Rustify learning sites, or Rust game servers.

[Live site](https://rustiphy.xyz/) | [Benchmark](#why-rustiphy-benchmarks) | [Pricing](https://rustiphy.xyz/#pricing) | [Security](https://rustiphy.xyz/security.html) | [Issues](https://github.com/truekiwwy/rustiphy/issues)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/slice-dark.svg">
  <img src="https://raw.githubusercontent.com/truekiwwy/rustiphy/main/docs/assets/slice-light.svg" width="1200" alt="The enqueue function with its 4 callers and 6 callees, in 504 of 900 tokens. Below, the architecture overview against graphify 0.9.132: 6.02x fewer tokens on kalyz-portal, 30.95x on LLM-Surgeon, 74.14x on mistral.rs.">
</picture>

## Why rustiphy? (Benchmarks)

**An overview that stays small.** The table sets the full report of graphify against the rustiphy map, which is capped at 900 tokens, so the ratio grows with the repository. It says nothing about finding one symbol: there the gain is 1.4x to 2x. Only mistral.rs is public, so it is the only row you can measure again.

| Repository | Files | graphify 0.9.132 | rustiphy | Report / capped map | Full build, graphify / rustiphy |
| :--- | ---: | ---: | ---: | ---: | ---: |
| kalyz-portal | 158 | 5,252 | **873** | 6.02x | 4.1 s / **0.12 s** |
| LLM-Surgeon | 411 | 26,247 | **848** | 30.95x | 19.2 s / **0.58 s** |
| mistral.rs | 1,647 | 65,536 | **884** | 74.14x | 107.2 s / **1.70 s** |

Run it again, with `uv` and `rustiphy` installed:

```sh
uv run benchmarks/overview_bench.py
```

- **Method.** Tokens of `GRAPH_REPORT.md` from graphify against `get_architecture_map` from rustiphy at its default budget. Code only, no LLM, exact `o200k` counts, LF line ends, fixed commits, one Windows machine. Builds start from an empty index: one run of graphify, median of 5 for rustiphy. Only mistral.rs is a public repository; the script also accepts the path of any local Git clone.
- **One symbol is a smaller gap.** On single symbol queries the gain is 1.4x to 2x, not 74x: 1,722 / 876 tokens on kalyz-portal, 1,146 / 762 on LLM-Surgeon, 1,221 / 889 on mistral.rs, averaged over the same 5 symbols per repository. graphify returned no node for 2 of the 5 on LLM-Surgeon and on mistral.rs, which lowers its average there.
- **1,699 or 1,647 files.** On mistral.rs, graphify counts 1,699 code files and rustiphy indexes 1,647. They share 1,638. graphify adds 61: 58 JSON, TOML and YAML files, 2 minified bundles and 1 `.d.ts`. rustiphy adds 9: 4 Dockerfiles, 1 Makefile, 3 HTML pages and 1 `.pyi`.
- **Earlier figures.** Our first local run showed 29.31x on LLM-Surgeon, on a copy of 508 files that also held uncommitted ones, and 6.08x on kalyz-portal, a 1% gap we have not explained. The table above uses commits anyone with the repository can check out.
- **Against ripgrep.** On 10 fixed questions, ripgrep with a well chosen pattern was exact on 9 and rustiphy on 7, for about the same number of tokens (302 and 306 on average). rustiphy won where names are ambiguous between repositories, ripgrep where the receiver has no type or the package is CommonJS. Details in [benchmarks/task_eval](https://github.com/truekiwwy/rustiphy/blob/main/benchmarks/task_eval/README.md).

<details>
<summary>Other measurements of that first local run</summary>

Each cell reads graphify / rustiphy. LLM-Surgeon had 508 files.

| Metric | kalyz-portal | LLM-Surgeon | mistral.rs |
| :--- | :--- | :--- | :--- |
| Build again without changes | 2.4 s / **0.05 s** | 2.8 s / **0.09 s** | 5.2 s / **0.14 s** |
| Refresh after editing 1 file / 10 files, rustiphy only | 0.10 / 0.13 s | 0.08 / 0.22 s | 0.71 / 0.76 s |
| Index size on disk | 3.5 MB / **0.7 MB** | 38.9 MB / **6.2 MB** | 165 MB / **23.3 MB** |

The graphify figures and the symbol queries were measured with the previous rustiphy version, which indexed the five dedicated languages only.

</details>

## Quick start

### Install

```sh
cargo install --git https://github.com/truekiwwy/rustiphy rustiphy
```

Then, in any repository:

```sh
cd path/to/repository
rustiphy build
rustiphy view
```

Ask for one symbol, with its callers and callees:

```sh
rustiphy query enqueue --depth 1 --budget 900
```

The first launch registers the MCP server with your coding agents and lists each file it creates or changes. Set `RUSTIPHY_NO_AUTO_SETUP=1` to prevent it, run `rustiphy disconnect` to undo it, and see [Agent setup](#agent-setup). If something looks wrong, `rustiphy doctor` checks the command, the agent configs and the index without changing anything.

<details>
<summary>Other ways to install</summary>

Prebuilt binaries, without a Rust toolchain: [release 0.1.7](https://github.com/truekiwwy/rustiphy/releases/tag/v0.1.7) has Windows and Linux x86_64 archives with SHA-256 files. Extract one and put `rustiphy` on your `PATH`.

From a clone:

```sh
git clone https://github.com/truekiwwy/rustiphy.git
cd rustiphy
cargo install --path crates/rustiphy-cli
```

From crates.io:

```sh
cargo install rustiphy
```

Use 0.1.2 or later. Release 0.1.0 is older: it reads Rust, Python, JavaScript and TypeScript only, and has no `serve`, `workspace` or `languages` command and no `get_symbol_source` tool.

With cargo, the binary goes to `~/.cargo/bin`.

</details>

## How it works

1. **Parse.** tree-sitter grammars and text analysis turn the code into a typed graph of symbols, calls and imports. No LLM is involved.
2. **Keep it live.** A file watcher refreshes the local graph as files change. On the hosted server, each push updates it.
3. **Answer within a budget.** Agents ask over MCP for a map, a symbol or a slice, and get an answer cut to a token budget, 900 by default.

## Pricing

The software is free. You pay us to run it.

| You are | You take | Price | Limits |
| :--- | :--- | :--- | :--- |
| One developer | Local CLI and MCP server, offline, no account | 0 EUR, MIT | None |
| A team with its own server | The same server with [Docker Compose](https://github.com/truekiwwy/rustiphy/blob/main/docs/SERVER_DEPLOY.md) | 0 EUR, MIT | None, with `edition = "self-hosted-unlimited"` |
| A team with no server to manage | Hosted pilot, private, 5 teams at most | Free during the pilot | pro: 10 members, 10 repositories. team: 100 members, 30 repositories |

After the pilot, hosting costs 10 EUR (pro) or 25 EUR (team) a month for the whole organization, not per person. No payment and no card during the pilot. Card payment through Polar opens only once it has been tested for real. To join, write to [contact@rustiphy.xyz](mailto:contact@rustiphy.xyz).

What the hosted server protects, and what it does not, is on the [security page](https://rustiphy.xyz/security.html).

## Comparison, and where others are better

Facts read in each project on 23 December 2026.

| | rustiphy | graphify | Whole files |
| :--- | :--- | :--- | :--- |
| Code graph | Calls and imports, 24+ languages | Calls and imports, about 40 languages | None, plain text |
| LLM | Never needed | Not for code. Docs and media use one | Nothing to build |
| Token budget | Maps and slices, 900 by default | CLI queries, 2,000 by default | Grows with the files |
| Shared MCP server | On your server, or hosted pilot | Hosted, with a free plan | None |
| License | MIT | Apache 2.0 | None needed |

Other code graphs for agents. This is not a ranking of speed or accuracy: we only measured graphify and Graphicle.

| | License, language | Links across repositories | Shared by a team |
| :--- | :--- | :--- | :--- |
| rustiphy | MIT, Rust | Packages, contracts, HTTP calls | MIT server with roles, or hosted pilot |
| [graphify](https://github.com/Graphify-Labs/graphify) | Apache 2.0, Python | Merges graphs. Links between repositories in its hosted product | Hosted, with a free plan |
| [codegraph](https://github.com/colbymchenry/codegraph) | MIT, TypeScript and Rust | Queries other indexed projects. No links between them in its README | Local. Hosted product in beta |
| [codebase-memory-mcp](https://github.com/DeusData/codebase-memory-mcp) | MIT, C | HTTP, gRPC, GraphQL and more | A graph file to commit |
| [GitNexus](https://github.com/abhigyanpatwari/GitNexus) | PolyForm Noncommercial, TypeScript | Groups of repositories, matched by contract | HTTP server, or paid enterprise offer |
| [Graphicle](https://github.com/Graphicle-AI/graphicle) | Apache 2.0, Rust | Imports between projects. HTTP routes inside one project | Free server with roles, docs and memory |
| [graf](https://github.com/ctxrs/graf) | Apache 2.0, Rust | Merges saved graphs | No server in its README |

Choose another tool when you need what it does better:

- **Docs, PDFs, images and video:** [graphify](https://github.com/Graphify-Labs/graphify) maps them too, parses more languages and has a hosted free plan.
- **Docs, memory and past sessions beside the code, or macOS:** [Graphicle](https://github.com/Graphicle-AI/graphicle) covers them, and parses more languages with a full grammar.
- **Editing and renaming symbols:** [Serena](https://github.com/oraios/serena) works through language servers. rustiphy only reads.
- **Pull request review:** [Greptile](https://www.greptile.com/docs/introduction) and CodeRabbit do it. rustiphy does not.
- **Search by meaning, at a large scale:** [Sourcegraph](https://sourcegraph.com/docs/api/mcp) also searches past commits and diffs, and a vector database suits questions without a symbol name. rustiphy matches names in the current code.

## FAQ

**How does the pilot work?**  
The hosted server is in a free private pilot, for 5 teams at most. Write to us: we create your organization by hand, with the limits of pro or team. No payment and no card during the pilot.

**What happens after the pilot?**  
Hosting will cost 10 EUR (pro) or 25 EUR (team) a month for the whole organization. Card payment, through Polar, opens only once we have tested it for real. You choose to continue, or you move to the same MIT server on your own machine.

**Can I host it myself?**  
Yes. The code is under the MIT license and the server runs with Docker Compose behind your reverse proxy. A private server can turn off every plan limit.

**How do repositories sync?**  
The server keeps a shallow clone of the branch you choose. A signed push webhook from GitHub or GitLab updates it. A private repository needs a read only token, set up with you in private.

**Where does my code go?**  
With the CLI, nowhere: it works offline. With the hosted server, a clone and its index stay on our server, and its operator can technically read them. [The security page](https://rustiphy.xyz/security.html) lists what is protected and what is not.

**Is rustiphy related to rustify?**  
No. rustiphy, spelled with ph, is an open source MCP code graph for AI coding agents covering rustiphy-core and rustiphy-compact on crates.io and docs.rs. It is unrelated to the rustify HTTP crate, Rustify learning sites, or Rust game servers.

**Does rustiphy need an LLM?**  
No. The graph, the queries and the token counts work without one. `rustiphy enrich` can add summaries with a local LLM if you want them.

## Reference

Everything below describes the current `main`.

### Agent setup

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

The launch prints each file it created or changed, on stderr. Before the first change to a file that exists, it keeps one copy beside it, `<file>.rustiphy-bak`, and never overwrites that copy. An entry you wrote yourself is kept as it is.

```sh
rustiphy setup                  # run it again, and see the state of each agent
rustiphy disconnect --dry-run   # list what would be removed
rustiphy disconnect             # remove the MCP entries and the skill; later versions do not add them back
```

Set `RUSTIPHY_NO_AUTO_SETUP=1` to disable automatic setup. `disconnect` is available from release 0.1.2.

To uninstall by hand, remove the `rustiphy` entry from each MCP config of the table, delete the `rustiphy` folder in each skill folder and in `~/.agents/skills`, then run `cargo uninstall rustiphy`. The `.rustiphy-bak` copies are left for you to delete: they can hold the tokens your config held. The indexes are the `.rustiphy` folders of your repositories.

#### Minimal Claude Code config

If you disable auto setup, register the MCP server by hand. Run this inside the repository:

```sh
claude mcp add rustiphy -- rustiphy mcp
```

Or add the JSON equivalent to `~/.claude.json` or a project `.mcp.json`:

```json
{"mcpServers": {"rustiphy": {"command": "rustiphy", "args": ["mcp"]}}}
```

`rustiphy mcp [PATH]` indexes the current directory when PATH is omitted and keeps the
graph current with a file watcher.

The MCP server exposes `get_architecture_map`, `search_symbols`, `get_context_slice`, `get_symbol_source`, `get_file_skeleton` and `find_callers`, plus three plain text tools: `search_code`, `list_files` and `read_slice`.

- `get_file_skeleton` takes `token_budget` (default 3000); longer skeletons are cut at a
  line boundary with a note.
- `get_symbol_source` returns the exact source lines of one symbol, resolved by node id, qualified
  name or unique short name; ambiguous names list the matching ids. It reads the file fresh from
  disk and takes `max_lines` (default 200, max 1000) and `token_budget` (default 3000).
- `search_symbols` takes `path` (path prefix) and `lang` (a language id from
  `rustiphy languages`, or an extension) next to `kind` and `limit`.
- `get_context_slice` and `find_callers` answer in a compact format: symbols grouped by
  file, then edges as `from>to` or `to<from`. Pass `verbose: true` to `get_context_slice`
  for one full row per symbol and edge, with communities.
- `search_code` takes a regex `query` and returns `path:line: content`, at most 50 matches and 8 KB,
  with lines cut at 200 characters. `list_files` takes `glob` and `max_depth` and returns at most 200
  paths and 8 KB. Both honor `.gitignore`, skip hidden files and take `repo` in a workspace.
- `read_slice` takes `file`, `start`, `end` and `line_numbers`, and returns at most 16 KB.
- On the HTTP server, a key with read access can search and read every non-ignored text file of the
  repositories it sees. Common key and `.env` file names are skipped; keep secrets out of git anyway.
- A name shared by more than 5 symbols returns the list of ids to choose from.
- Limits per call: `depth` 6, `limit` 100, `max_lines` 1000, `token_budget` 100 to 8000, `symbols` 32, `max_communities` 100, `query` 500 bytes.
  Unknown parameters are refused.

### Languages

Every file goes through the most precise engine available, and symbols never link across unrelated languages.

| Engine | Languages | What you get |
| --- | --- | --- |
| Dedicated extractors | Rust, Python, JavaScript, TypeScript, TSX | Definitions, imports, calls, aliases, reexports, constants, macros, JSX, light type inference (Rust) |
| tree-sitter queries (default build) | C, C++, Go, Zig, Java, Kotlin, C#, PHP, Ruby, Bash, Lua, Dart, Elixir | Definitions, imports, inheritance where the language has it, calls the file itself can prove |
| tree-sitter queries (default build), structure only | HTML, CSS, GraphQL, Protobuf, HCL/Terraform, Dockerfile | Ids, custom properties, types, services, blocks, build stages; almost no links |
| tree-sitter queries (opt in) | Swift, Scala, SQL (`lang-large`), JSON, YAML, TOML (`lang-config`) | Same as above; data formats give top level keys only |
| Text analysis (fallback) | Luau, Solidity, Haskell, OCaml, F#, Erlang, Clojure, Julia, Nim, Odin, Crystal, R, Perl, PowerShell, Batch, Nix, GLSL, WGSL, HLSL, Metal, CUDA, Verilog, VHDL, Assembly, GDScript, Objective-C, Fortran, COBOL, Pascal, Ada, Groovy, SCSS, Vue, Svelte, Make, CMake, Just and more | Definitions with real line ranges, file imports, calls to a function the same file defines once |
| Text analysis (unknown extension) | Anything else that reads like code | Same, only when at least one definition is found |
| Your own rules | Languages declared in `rustiphy.toml` | Same as the fallback, with your patterns |

`rustiphy languages` prints the full list with the engine, the Cargo feature and the files of each one. `rustiphy build` reports how many files each engine handled and how many were skipped.

Files are recognized by `rustiphy.toml`, then exact name (`Dockerfile`, `Makefile`, `CMakeLists.txt`, `Jenkinsfile`...), extension (`.h`, `.m`, `.pl`, `.fs` and `.v` are settled by content), then shebang.

#### Cargo features

| Feature | Grammars | Default |
| --- | --- | --- |
| `lang-systems` | C, C++, Go, Zig | yes |
| `lang-jvm-dotnet` | Java, Kotlin, C# | yes |
| `lang-scripting` | PHP, Ruby, Bash, Lua, Dart, Elixir | yes |
| `lang-web` | HTML, CSS, GraphQL | yes |
| `lang-infra` | Protobuf, HCL/Terraform, Dockerfile | yes |
| `lang-large` | Swift, Scala, SQL (about 22 MB of parser tables) | no |
| `lang-config` | JSON, YAML, TOML | no |
| `lang-all` | everything above | no |

A language whose feature is off falls back to text analysis; JSON, YAML and TOML are then not indexed at all.

```sh
cargo install --path crates/rustiphy-cli --features lang-all     # every grammar
cargo install --path crates/rustiphy-cli --no-default-features   # smallest binary
```

#### Declare a language

Put a `rustiphy.toml` at the repository root. No rebuild of `rustiphy` is needed, and a running server picks up changes to the file.

```toml
[[language]]
id = "acme"                        # lowercase, not a built-in id
extensions = ["acme"]              # may take over a built-in extension
filenames = ["Acmefile"]           # optional; a trailing * matches any end
shebangs = ["acme"]                # optional
line_comments = ["//"]
block_comments = [["/*", "*/"]]
strings = ["\""]
blocks = "braces"                  # braces | indent | end_keyword | line
# end_keyword = "end"              # with blocks = "end_keyword"
imports = ['^use "(?P<path>[^"]+)"']

[language.definitions]             # module, function, method, struct, class, enum,
function = ['^job (?P<name>\w+)']  # trait, interface, type, const, macro
struct = ['^shape (?P<name>\w+)']
```

Patterns are linear time regular expressions (no lookaround) where `^` and `$` match at line ends, applied after comments are removed. An invalid pattern stops the build with the language and the rule at fault. `rustiphy.toml` holds at most 256 KiB, 32 languages, 128 patterns in all and 64 entries in any other list of a language. Behind a symbolic link it is refused, and `tsconfig.json` and `jsconfig.json` are ignored.

#### Limits

- A call is linked only when the file proves its target. Calls on a receiver of unknown type, builtins and external packages produce no edge, so `find_callers` can miss callers outside Rust, Python, JavaScript and TypeScript. It is not a proof that code is unused. On an untyped receiver, or inside a macro such as `tokio::select!`, callers are missed in these languages too: check with `rg` before you delete or rename.
- Text analysis links calls within one file only, and only when written `name(...)`: languages that call without parentheses (Haskell, OCaml, Clojure, PowerShell, Batch, Nix) get few or no call edges.
- C and C++ prototypes are not indexed, and heavy macros can hide a definition. Kotlin types whose whole body sits on one line may be missed by the grammar.
- C# properties and fields, CSS selectors and Terraform references are left out on purpose.
- Binary files, files that are not UTF-8 (text analysis only), generated files, lockfiles, minified bundles, and `vendor`, `build`, `out`, `obj`, `Pods` directories (outside the five dedicated languages) are skipped.
- SCSS goes through text analysis: its grammar crate does not compile with MSVC. Grammars cannot be loaded at run time: that needs `unsafe` dynamic libraries, which this workspace forbids.
- Each Git worktree builds its own index and answers for its own branch. Worktrees in a hidden or ignored folder are skipped by the parent. A worktree in a visible folder that is not ignored is indexed twice by the parent: add it to `.gitignore` or `.ignore`.

### Multiple repositories

Query several local repositories as one graph, with the links between them.

```sh
rustiphy workspace init ../api ../web  # write rustiphy-workspace.toml (no argument: every repository directly under the folder)
rustiphy workspace build               # refresh indexes and links (--links prints each link with its proof)
rustiphy workspace status              # repositories, links and problems, without building
rustiphy workspace query SYMBOL...     # compact subgraph around symbols of any repository
rustiphy mcp --workspace PATH          # MCP server over the whole workspace
```

`rustiphy-workspace.toml`:

```toml
[workspace]
name = "shop"
links = ["package_dep", "contract", "http_call"]  # optional, all by default

[[repo]]
id = "api"
path = "../api"
branch = "main"              # optional, only checked: a warning when the working tree is on another one
hosts = ["api.shop.test"]    # optional, hosts it serves, for calls to absolute URLs
exclude = ["legacy/"]        # optional, .gitignore patterns, workspace only

[[repo]]
id = "web"
path = "../web"
```

- `rustiphy mcp` started in the workspace folder, or in a repository that a workspace file in a parent folder lists, serves the whole workspace. Any other repository behaves as before.
- A workspace file found this way may only list folders inside its own folder, because it can come with a cloned repository. For a layout with `../` paths, such as the one above, name it: `rustiphy mcp --workspace PATH`.
- Ids: files are `repo:path`, symbols `repo:path::symbol`, routes `repo:path::GET /users/{id}`. A single repository keeps `path#symbol`.
- Each repository keeps its own `.rustiphy/index.redb`. Facts and links live in `.rustiphy-workspace/links.redb` beside the workspace file. Consider adding `.rustiphy-workspace/` to `.gitignore`.

| Link kind | What it connects |
| --- | --- |
| `package_dep` | `Cargo.toml`, `package.json`, `pyproject.toml` and `go.mod` dependencies, by name or local path; plus imported symbols for Rust, JavaScript/TypeScript and Python |
| `contract` | OpenAPI operations with routes and calls of the same method and path, `openapi-typescript` schema types, Protobuf messages and services through generated modules, GraphQL root fields with `gql` documents and JavaScript resolver maps, literal paths to a contract file |
| `http_call` | Literal `fetch`, `axios`, `reqwest`, `requests` and `httpx` calls with routes of axum, actix, express, fastify, FastAPI, Flask and Next.js |

A link needs exactly one possible target. Anything ambiguous is left out and counted by `workspace build`.

Limits:

- URLs, prefixes and methods built at run time are not resolved.
- Wildcard routes are not linked.
- A relative URL is matched against every repository, so it links only when a single one serves that path.
- Package versions are not compared.
- Rust symbols are linked only when imported from the crate root.
- Go dependencies link manifests only.
- OpenAPI must be block YAML or indented JSON.
- Next.js `basePath` and proxy rewrites are ignored.
- Repositories may not contain one another.
- `view`, `watch` and `enrich` work on one repository.

Measurements are in [docs/WORKSPACE_BENCHMARKS.md](https://github.com/truekiwwy/rustiphy/blob/main/docs/WORKSPACE_BENCHMARKS.md).

### Server

`rustiphy serve` hosts workspaces for several users over authenticated MCP (Streamable HTTP, stateless). The local CLI and the stdio MCP server stay free, offline, without an account, and are unchanged.

```sh
cp .env.example .env && chmod 600 .env   # set both secrets: openssl rand -hex 32
docker compose up -d --build
curl 127.0.0.1:7850/healthz
```

Create an organization, a repository and an API key at `/admin`, then point the client at the server:

```json
{"mcpServers": {"rustiphy": {"type": "http", "url": "https://api.rustiphy.xyz/mcp", "headers": {"Authorization": "Bearer rsk_..."}}}}
```

| Plan | EUR per month | Members | Repositories, workspaces, API keys, webhooks (each) | Hosted queries |
| --- | --- | --- | --- | --- |
| pro | 10 | 10 | 10 | yes |
| team | 25 | 100 | 30 | yes |

These are the sizes of the hosted server at `api.rustiphy.xyz`, in a free private pilot of 5 teams at most. Organizations are created by hand: write to [contact@rustiphy.xyz](mailto:contact@rustiphy.xyz). Your own server has no limits with `edition = "self-hosted-unlimited"`.

The server does not handle TLS: put a reverse proxy in front. See [docs/SERVER_DEPLOY.md](https://github.com/truekiwwy/rustiphy/blob/main/docs/SERVER_DEPLOY.md). The server can take payments through Polar: see the billing section of the same document. It has not received a real payment yet.

### Index and performance

- The index lives in `.rustiphy/index.redb`. Files are read again only when their size or
  modification time changed (an edit made in the last 2 seconds is always hashed again).
- Rust method calls resolve through the receiver's inferred type: parameters and annotated
  `let`s, constructors such as `Type::new()` or struct literals, and struct fields. An untyped
  receiver never falls back to a repo wide guess, so a std method name on an unknown receiver
  produces no edge.
- JavaScript and TypeScript imports honor `compilerOptions.paths` and `baseUrl` from
  `tsconfig.json` or `jsconfig.json` at the repository root; configured aliases map to exact
  files. Without a config, `@/` and `~/` keep the generic root alias fallback.
- Skipped by default: `.git`, `target`, `node_modules`, `.venv`, `venv`, `__pycache__`,
  `dist`, `.next`, `.nuxt`, `.svelte-kit`, `.turbo`, `.tox`, `.mypy_cache`, `.pytest_cache`,
  anything in `.gitignore` or `.ignore`, minified bundles (by name or by line length),
  `*.d.ts`, binary and generated files, lockfiles, and files above 2 MiB. Skipped files are
  remembered and not read again until they change.
- An index with an older schema, an unreadable record, or a file written by an older redb
  is rebuilt automatically. An unreadable file is kept as `index.redb.old`. Summaries from
  `rustiphy enrich` live in the same file, so after a redb format change they are
  regenerated by running `rustiphy enrich` again.

### Commands

```sh
rustiphy build [PATH]            # create or refresh .rustiphy/index.redb (alias: index)
rustiphy view [PATH]             # explore the graph in your browser (port 7842), at the printed address: it holds a token
rustiphy query SYMBOL...         # compact subgraph around symbols, within a token budget
rustiphy skeleton FILE           # file with function bodies stubbed out
rustiphy bench [PATH]             # compare token cost with and without rustiphy
rustiphy languages [PATH]        # list languages, their engine, Cargo feature and files
rustiphy enrich [PATH]           # summarize symbols with a local LLM
rustiphy mcp [PATH]              # MCP server over stdio, with a live file watcher
rustiphy setup                   # register with your coding agents
rustiphy disconnect [--dry-run]  # undo it
rustiphy doctor [PATH]           # read-only check of the command, agent configs and index
rustiphy watch [PATH]            # keep the index up to date as files change
rustiphy workspace CMD           # several repositories as one: init, build, status, query

```

Useful options:

* `query --depth 2 --budget 900 --direction both|callers|callees --verbose --path .`
* `skeleton --focus name1,name2` keeps those function bodies intact.
* `view --port 0 --no-open` picks any free port and does not open a browser.

#### Local LLM summaries

`enrich` (or `build --semantic`) queries a local endpoint compatible with OpenAI for one line symbol summaries, cached by BLAKE3 content hash so unchanged code is never summarized twice (0 cloud tokens). The default target is Ollama at `http://localhost:11434/v1` with `qwen2.5-coder:7b`.

Override with flags or environment variables:

| Flag | Variable |
| --- | --- |
| `--llm-url` | `RUSTIPHY_LLM_URL` |
| `--llm-model` | `RUSTIPHY_LLM_MODEL` |
|  | `RUSTIPHY_LLM_API_KEY` |

`--concurrency` sets how many requests run at once (default `4`).

### Crates

| Crate | Role |
| --- | --- |
| `rustiphy-core` | Language registry, AST and text extraction, code graph, `redb` storage, watcher |
| `rustiphy-compact` | Token budgets, compact DSL, graph slicer, AST skeletons |
| `rustiphy-llm` | Local LLM summaries cached by content hash |
| `rustiphy` | CLI, MCP server, setup for several agents, and web viewer |

## Privacy and license

The website sets no cookie and loads nothing from another domain: No trackers. No third party cookies. The local CLI works offline.

MIT, see [LICENSE](https://github.com/truekiwwy/rustiphy/blob/main/LICENSE).
