# Workspace benchmarks

Windows 11, release build, medians of 5 runs, wall clock including process start. Tokens are exact `o200k` counts (tiktoken).

## Demo (5 small repositories)

The fixture is `benchmarks/workspace-demo`:

- `contracts`: OpenAPI, Protobuf, GraphQL
- `api`: Rust axum
- `billing`: Python FastAPI
- `web`: TypeScript
- `ui-kit`: npm package

Reproduce with:

```sh
uv run benchmarks/workspace_bench.py path/to/rustiphy
```

Scenario: rename the route `GET /users/{id}` in `api` and its operation in `contracts`, adapt the callers in `web` and `billing`, rebuild, then ask the MCP server who calls it and read the exact source of all 5 symbols involved. The script checks that callers in `web` and `billing` come back and that `get_symbol_source` equals the lines on disk.

| Measure | Result |
| --- | --- |
| Links found | 23 of 23 expected |
| False links | 0 |
| Missed links | 0 |
| Cold build | 92 ms |
| Build without change | 56 ms |
| Build after one file edited in `api` | 65 ms |
| `find_callers` over MCP | 0.7 ms |
| `links.redb` | 60 KiB (local indexes 364 KiB in total) |
| Tokens from rustiphy | 563 for 7 calls |
| Tokens to read the touched files | 725 |
| Tokens for every file | 2,207 |

Notes:

- The fixture holds 4 decoys that must stay unlinked: a call to another host with a similar path, `/health` served by two repositories, a DELETE nobody serves, and a URL known only at run time. It also holds types that share a name without sharing a contract.
- Files are about 20 lines long, so the token gain here is small (22%). See the next section for real sizes.
- "Expected" was written by hand-checking the output, so 0 false on this fixture is a regression guard more than an independent measurement.

## Real repositories (read-only copies)

5 local repositories, 3,350 indexed files, 81,911 nodes: shard, mistral.rs, candle, LLM-Surgeon, kalyz-portal. The copies were exported with `git archive`, and the originals were not touched.

| Measure | Result |
| --- | --- |
| Cold build of everything | 3.9 s |
| Build without change | 0.78 s |
| Build after one file edited in candle | 0.77 s |
| Links | 3,109, all `package_dep` |
| `links.redb` | 1.7 MB after a first build, 3.3 MB after edits |
| Local indexes | 44.6 MB |

### Precision

A separate Python script (not in the repository) re-checked the 3,081 links between Rust symbols: the consumer file names `crate::symbol`, and the target file declares it public in that crate. 3,081 confirmed, 0 false. The other 28 links join manifests and were not checked by it. Missed links were not measured.

No HTTP or contract link exists between these repositories. 36 HTTP calls were left unlinked: 9 to hosts no repository declares, 27 with a run-time URL or method.

### Callers queries at depth 1

| Symbol | Answer tokens | Tokens of the files it names | Files |
| --- | --- | --- | --- |
| `GgufModelBuilder` | 331 | 22,751 | 9 |
| `TextModelBuilder` | 463 | 23,863 | 15 |
| `best_device` | 226 | 30,977 | 4 |

The baseline assumes the agent already knows which files to open.

## Single repository, before and after

Times in ms, medians of 5 alternated runs, shown as before / after.

| Repository | Cold build | No change | Query |
| --- | --- | --- | --- |
| rustiphy | 187.0 / 186.5 | 25.1 / 25.0 | 134.1 / 133.8 |
| mistral.rs | 1560.6 / 1538.8 | 128.2 / 124.0 | 568.7 / 544.3 |

Query output is identical byte for byte, and the index schema stays 9. The binary grows by 1.0 MB (2.3%).
