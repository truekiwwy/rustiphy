JavaScript and TypeScript resolution release.

### Fixes
- Calls on typed class fields now resolve to the method of the field's class, within a repository and across repositories of a workspace. The type comes from an annotation (`private client: SdkClient`), a constructor property or an assignment (`this.client = new SdkClient()`). Optional chaining and awaited generic calls (`await x.f<T>()`) are covered.
- Subpath imports (`@scope/pkg/subpath`) now resolve through `package.json#exports`, including nested conditions, `*` patterns and `null` exclusions. When a target points at build output that is not in the repository, such as `dist/`, the matching source under `src/` is used.
- Removed false positives between JavaScript and TypeScript symbols of the same repository, such as a `Map.get()` call attributed to `BlockStore.get`. Call graphs of existing repositories can therefore change. The index schema goes from `10` to `11` and the workspace facts cache from `2` to `3`: existing indexes rebuild automatically on first launch.

### Known limitations / Backlog (0.1.5)
These calls are not linked yet:
- Local variables: `const pt = new Platinum()`.
- Chained member calls: `this.pt.volumes.open()`.
- Type aliases: `type X = Platinum`.
- Methods inherited from an SDK class.

Server, seen on Windows and not new in this release:
- A sync can fail with `Unable to create '.git/shallow.lock': File exists` after a repository goes over the size limit. The test `repositories_stay_under_the_size_limit` fails intermittently for this reason.
