JavaScript and TypeScript call resolution release, with prebuilt binaries.

### Upgrade note
- The index schema goes to version 12. An existing local index is rebuilt automatically the first time 0.1.6 runs in a repository. Nothing to do by hand.

### Features
- JavaScript and TypeScript calls now follow typed local variables, chained member calls, type aliases, inherited methods, interface fields and factory return types. For example, `rt.portal.getMe()` is linked to the `getMe` returned by the factory behind `portal`.
- Built-in method names (`get`, `set`, `map`) and globals (`Date`, `Promise`) no longer link to unrelated project methods.
- `rustiphy doctor`: a read-only check of the command, the agent configs and the index.
- Prebuilt binaries for Windows and Linux (x86_64), each with a SHA-256 file.

### Performance
- The nine MCP tool definitions take 18% fewer tokens: 1,186 instead of 1,441 (o200k, compact JSON).

### Accuracy
Call edges checked against the TypeScript compiler, right / wrong:

| Repository | 0.1.5 | 0.1.6 |
| --- | --- | --- |
| MedalSocial-SDK | 3,671 / 213 | 3,918 / 152 |
| meda | 1,576 / 41 | 1,580 / 33 |
| zod | 3,776 / 613 | 3,893 / 410 |

### Fixes
- Server: git processes that time out are reaped and their locks cleared. This was the `.git/shallow.lock` failure listed in 0.1.5.
- Server: the tree, the recorded commit and the served graph stay consistent after a failed rebuild, by @FredApps in [#6](https://github.com/truekiwwy/rustiphy/pull/6).
- Paths, ids and qualified names are escaped in the compact output and the map, by @FredApps in [#22](https://github.com/truekiwwy/rustiphy/pull/22).
- LLM authentication failures are reported as errors, and prompts are built in chunks, by @FredApps in [#24](https://github.com/truekiwwy/rustiphy/pull/24).

### Binaries
| System | File |
| --- | --- |
| Windows x86_64 | [rustiphy-v0.1.6-x86_64-pc-windows-msvc.zip](https://github.com/truekiwwy/rustiphy/releases/download/v0.1.6/rustiphy-v0.1.6-x86_64-pc-windows-msvc.zip) |
| Linux x86_64 (glibc) | [rustiphy-v0.1.6-x86_64-unknown-linux-gnu.tar.gz](https://github.com/truekiwwy/rustiphy/releases/download/v0.1.6/rustiphy-v0.1.6-x86_64-unknown-linux-gnu.tar.gz) |

Add `.sha256` to a link to get its checksum. Extract the archive and put `rustiphy` on your `PATH`. With a Rust toolchain: `cargo install rustiphy`.

### Known limitations
- The binaries are not signed: Windows may show a SmartScreen warning.
- No macOS binary, and rustiphy is not tested on macOS.
- Some wrong call edges remain in JavaScript and TypeScript, see the table above.

**Full changelog**: https://github.com/truekiwwy/rustiphy/compare/v0.1.5...v0.1.6
