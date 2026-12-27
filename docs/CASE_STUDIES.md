# Case studies

Win: asked who calls `finalizeIssue` in zod, `find_callers` returned the 9 calling symbols in 424 o200k tokens, against 592 for 16 lines of `rg`. Loss: on `HiArgs::matcher` in ripgrep, `rg` output was 3 times smaller (55 against 167 o200k). Every session also pays a fixed cost before any question: 1,186 o200k tokens of tool definitions at commit 2acc653 (1,441 in the published 0.1.5), plus 68 of server instructions.

## Conditions

- Date: 2026-12-27.
- Machine: Windows 11 Pro, Intel i5-12400F, 64 GB RAM. Other programs were open.
- rustiphy: built from source at commit 2acc653 (0.1.5 plus unreleased changes). The published 0.1.5 gives slightly different edge counts.
- ripgrep 16.0.0, fd 10.5.2.
- Times are medians of 5.
- Shell commands and builds are timed as a whole process.
- MCP times are one call to a running server. They exclude process start. Do not read them as a race with `rg` or `fd`.
- `est` is bytes / 4. `o200k` is an exact count.

Repositories (shallow clones):

| Repository | Commit |
|---|---|
| colinhacks/zod | 43ef1883df72bf73116cd49c5f9e5be057a6ced1 |
| BurntSushi/ripgrep | 496a9db8afade4e21334133af92fabff15f7cf4e |
| Medal-Social/MedalSocial-SDK | d4013f00ba3cb336012236d847f0147b957c97e0 |
| Medal-Social/meda | bf3ebf823e78daee018a84a89473dcec7cacda59 |

Fixed cost per session: 9 tool definitions, 1,186 o200k tokens in compact JSON at 2acc653 (1,441 in the published 0.1.5), plus 68 for the server instructions.

## Reproduce

1. `git clone --depth 1` the repository. For the same commit: `git fetch --depth 1 origin HASH`, then `git checkout HASH`.
2. Build rustiphy: `cargo build --release`.
3. Run with absolute paths:

```sh
RUSTIPHY_NO_AUTO_SETUP=1 uv run benchmarks/case_studies/run.py RUSTIPHY REPO OUT_DIR < benchmarks/case_studies/zod.json
```

`RUSTIPHY_NO_AUTO_SETUP=1` keeps the binary from registering with your agents.

## Indexing

| Repository | Files | Nodes | Edges | Cold build | No-op build | Index size |
|---|---|---|---|---|---|---|
| zod | 534 | 6,822 | 14,273 | 429 ms | 48 ms | 4,546,560 bytes |
| ripgrep | 115 | 3,830 | 9,412 | 203 ms | 37 ms | 1,642,496 bytes |

## Case 1: callers of finalizeIssue in zod

| Command | Bytes | est | o200k | Time | Result |
|---|---|---|---|---|---|
| `find_callers`, depth 1 | 1,379 | 344 | 424 | 0.5 ms | Complete (truncated=0), 9 calling symbols |
| `rg -n -M 200 '\bfinalizeIssue\b'` | 2,060 | 515 | 592 | 22.0 ms | 16 lines |

Checked by hand: the 16 lines hold 11 calls, all inside the 9 symbols. The other 5 are the definition, a comment, a string label and two long lines that `rg` omits because of `-M`.

The fixed cost (1,186 o200k at 2acc653, 1,441 in 0.1.5, plus 68) is larger than the difference here.

First 10 lines of the `find_callers` answer:

```text
# META: repo=zod | nodes=11/6822 | edges=9 | tokens=424/700 | truncated=0
# NODES (file, then: id lines sig)
packages/zod/src/v4/core/util.ts
 0 1021-1056 function finalizeIssue( iss: errors.$ZodRawIssue, ctx: schemas.ParseContextInternal | undefined, config: $ZodConfig ): e...
 10 1-1375 file
packages/zod/src/v4/core/schemas.ts
 1 3298-3474 $ZodRecord: core.$constructor<$ZodRecord> = /*@__PURE__*/
 5 3552-3591 function handleMapResult( keyResult: ParsePayload, valueResult: ParsePayload, final: ParsePayload<Map<unknown, unknown>>...
 6 2462-2489 function handleUnionResults(results: ParsePayload[], final: ParsePayload, inst: $ZodUnion, ctx?: ParseContext)
 7 334-335 toStandardResult = (r: ParsePayload, ctx: ParseContextInternal)
```

## Case 2: a common method name in ripgrep

| Command | Bytes | est | o200k | Result |
|---|---|---|---|---|
| `find_callers HiArgs::matcher`, depth 1 | 482 | 120 | 167 | 2 callers: `search`, `search_parallel` |
| `rg '\bmatcher\(\)'` | 185 | 46 | 55 | 3 lines |

`rg` is 3 times smaller here. What the graph adds: the third `rg` line (`crates/searcher/src/searcher/core.rs:131`) calls another `matcher` method, and rustiphy leaves it out.

The whole `find_callers` answer:

```text
# META: repo=ripgrep | nodes=4/3830 | edges=2 | tokens=167/700 | truncated=0
# NODES (file, then: id lines sig)
crates/core/flags/hiargs.rs
 0 386-420 HiArgs::pub(crate) fn matcher(&self) -> anyhow::Result<PatternMatcher>
 3 39-110 pub(crate) struct HiArgs
crates/core/main.rs
 1 107-155 fn search(args: &HiArgs, mode: SearchMode) -> anyhow::Result<bool>
 2 164-241 fn search_parallel(args: &HiArgs, mode: SearchMode) -> anyhow::Result<bool>
# EDGES (from>to, to<from)
calls
 0<1,2
```

## Case 3: file skeletons

`get_file_skeleton` keeps signatures and drops bodies. The answer is partial by design.

| File | Whole: bytes / est / o200k | Skeleton: bytes / est / o200k | Time |
|---|---|---|---|
| zod `parse.ts` | 12,907 / 3,226 / 3,501 | 7,493 / 1,873 / 2,037 | 4.0 ms |
| ripgrep `hiargs.rs` | 64,814 / 16,203 / 13,994 | 11,917 / 2,979 / 2,902 | 11.1 ms |

The gain is small on `parse.ts`, which has many short functions. Count the fixed cost against it: 1,186 o200k at 2acc653 (1,441 in 0.1.5), plus 68.

## Case 4: text search and listing

The smaller number for a partial answer is a cap, not compression. An agent using `rg | head -50` gets a similar cap.

| Question | Command | Bytes | est | o200k | Lines | Time | Answer |
|---|---|---|---|---|---|---|---|
| zod, `safeParse` | `search_code` | 4,860 | 1,215 | 1,361 | | 14.4 ms | Partial: first 50 matches |
| zod, `safeParse` | `rg` | 241,805 | 60,451 | 76,764 | 2,100 | 23.6 ms | Complete (lines over 200 columns omitted by `-M`) |
| ripgrep, `matcher` | `search_code` | 4,088 | 1,022 | 1,064 | | 13.4 ms | Partial: first 50 matches |
| ripgrep, `matcher` | `rg` | 104,269 | 26,067 | 29,632 | 1,195 | 16.9 ms | Complete (lines over 200 columns omitted by `-M`) |
| zod, `*.ts` files | `list_files` | 7,462 | 1,865 | 2,086 | | 12.1 ms | Partial: first 200 paths |
| zod, `*.ts` files | `fd -e ts` | 19,708 | 4,927 | 5,697 | 484 | 20.1 ms | Complete |
| ripgrep, `*.rs` files | `list_files` | 2,947 | 736 | 910 | | 9.5 ms | Complete |
| ripgrep, `*.rs` files | `fd -e rs` | 2,947 | | 910 | | 18.2 ms | Complete |

On ripgrep's `*.rs` files the content is the same: no gain.

For an absent pattern (`zzz_absent_pattern`), both tools say nothing is there.

| Repository | `search_code` | `rg` |
|---|---|---|
| zod | 33.8 ms | 23.4 ms |
| ripgrep | 13.7 ms | 17.1 ms |

`read_slice`:

| Range | Bytes | o200k | Time |
|---|---|---|---|
| zod `util.ts` 1021-1050 | 1,719 | 441 | 3.5 ms |
| ripgrep `hiargs.rs` 386-428 | 1,607 | 328 | 2.6 ms |

Any saving in this section also has to repay the fixed cost: 1,186 o200k at 2acc653 (1,441 in 0.1.5), plus 68.

## Case 5: across two repositories

MedalSocial-SDK (507 files) and meda (669 files) have 191 package links. The count is the same with the published 0.1.5 and with 2acc653. Versions before 0.1.4 found 2.

Not linked, and reported: 18 HTTP calls with a run-time URL or method, and 3 routes on a router with no proven mount.

```sh
rustiphy workspace init MedalSocial-SDK meda
rustiphy workspace build
rustiphy workspace query meda:src/booking/time-screen.tsx::TimeScreen --depth 1 --direction callers --budget 1500
```

The query answer is 485 tokens by rustiphy's own count (truncated=0). It names two functions in the SDK. Both were checked in the source.

| Function | File and lines | Renders `TimeScreen` at |
|---|---|---|
| `WhenStep` | `packages/booking/src/react/BookingWizard.tsx` 763-889 | line 819 |
| `TimeStep` | `packages/booking/tests/support/legacy-steps.tsx` 289-343 | line 307 |

`rg` over both folders finds these lines too. What the graph adds is the enclosing function and the proof by package import.

## When not to use rustiphy

- You need every match.
- You already know the exact pattern and the repository is small.
- You have a one-off question, where 1,186 to 1,441 tokens of definitions cost more than the answer saves.

## Limits of this page

- One machine.
- Four repositories that we picked.
- No agent session was measured.
- No claim on task success.
