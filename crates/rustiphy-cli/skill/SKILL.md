---
name: rustiphy
description: Explore a repository through the rustiphy MCP code graph instead of reading whole files. Use whenever the user mentions rustiphy or rustify, or asks to explore, understand, analyze, review or refactor code in a repository.
---

# rustiphy

The `rustiphy` MCP server holds a live code graph of the current repository. Its answers are
smaller than the files they describe and are measured in real tokens. Use it before any file read
or `grep`.

## Order of work

1. `get_architecture_map`: call it first on an unfamiliar repository to see its communities and hubs.
2. `search_symbols`: locate a symbol by name or signature text. Pass the returned id along.
3. `get_context_slice`: read a symbol with its callers, callees, signatures and `file:line`.
   Raise `depth` or `token_budget` only when the slice is not enough.
4. `get_file_skeleton`: read a file with function bodies stubbed out. Put the functions you need
   in full in `focus_symbols`.
5. `find_callers`: run it before changing a signature, renaming or deleting code.

## Rules

- Do not open a whole file or chain `grep` calls to find code the graph already knows.
- Open the real file only for the exact lines you are about to edit.
- If the tools are missing, the server is not running: say so and fall back to normal reads.
- The graph follows file changes on its own; do not rebuild it by hand.
