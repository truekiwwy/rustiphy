Plain text search and file reading release.

### Features
- Three compact MCP tools, available by default: `search_code` (regex search, `path:line: content`), `list_files` (glob and depth) and `read_slice` (line range of a file).
- A filter keeps sensitive files out of them.
- Strict caps: `search_code` returns at most 50 matches and 8 KB with lines cut at 200 characters, `list_files` at most 200 paths and 8 KB, `read_slice` at most 16 KB. On searches and listings this bounds a call to about 1,100 to 2,050 tokens at most.

### Performance
- `search_code` searches files in parallel with `rayon`. On `microsoft/vscode` `src/` (14,262 files): 77 ms for a frequent pattern, 810 ms for an absent pattern, about 2.3x faster.

### Costs and limits of the new tools
- The three tool definitions add a fixed cost of about 444 tokens per session.
- A truncated answer is partial: do not read it as the full list of matches, files or lines.

### Known limitations / Backlog (0.1.6)
These calls are not linked yet:
- Local variables: `const pt = new Platinum()`.
- Chained member calls: `this.pt.volumes.open()`.
- Type aliases: `type X = Platinum`.
- Methods inherited from an SDK class.

Server, seen on Windows:
- A sync can fail with `Unable to create '.git/shallow.lock': File exists` after a repository goes over the size limit. The test `repositories_stay_under_the_size_limit` fails intermittently for this reason.
