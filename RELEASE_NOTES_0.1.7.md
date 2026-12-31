Memory and stability release.

### Upgrade note
- The index schema goes to version 13. An existing local index is rebuilt automatically the first time 0.1.7 runs in a repository. Nothing to do by hand.

### Fixes
- TypeScript: cyclic generic constraints (`<A extends B, B extends A>`) no longer cause unbounded recursion during indexing.

### Performance
- Lower peak memory while building and loading the index: repeated references are stored once, file paths are shared, and scanned files are moved into the graph instead of copied.

### Binaries
| System | File |
| --- | --- |
| Windows x86_64 | [rustiphy-v0.1.7-x86_64-pc-windows-msvc.zip](https://github.com/truekiwwy/rustiphy/releases/download/v0.1.7/rustiphy-v0.1.7-x86_64-pc-windows-msvc.zip) |
| Linux x86_64 (glibc) | [rustiphy-v0.1.7-x86_64-unknown-linux-gnu.tar.gz](https://github.com/truekiwwy/rustiphy/releases/download/v0.1.7/rustiphy-v0.1.7-x86_64-unknown-linux-gnu.tar.gz) |

Add `.sha256` to a link to get its checksum. Extract the archive and put `rustiphy` on your `PATH`.

### Known limitations
- The binaries are not signed: Windows may show a SmartScreen warning.
- No macOS binary, and rustiphy is not tested on macOS.

**Full changelog**: https://github.com/truekiwwy/rustiphy/compare/v0.1.6...v0.1.7
