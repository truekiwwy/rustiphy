# Sprint 01 videos

## Render

From `marketing/video`:

```
node sprint-01/build.mjs
```

It takes about 1 minute. With `captions` as argument, it only rewrites the .srt and .vtt files.

It needs the Remotion install of `marketing/video`. Its `package.json` is not in git yet.

Output goes to the ignored folder `sprint-01/out/`:

- `cross-repo.mp4` (42 s) and `cross-repo-thumb.png`
- `bounded.mp4` (45 s) and `bounded-thumb.png`

Both videos are 1920x1080, 30 fps, no audio, with captions burned in.

The .srt and .vtt files are for upload. They repeat the burned captions, so upload them but leave them off by default.

The voice-over is the caption text, to be read as is. No voice was generated.

Figures live in `data.json`.

## Film 1: cross-repo

| Timecode | Screen | Voice-over |
|---|---|---|
| 0-6 | Title "You change a component. Who breaks in the other repo?" | You change a component in one repo. Who renders it in the other one? |
| 6-14 | Two panels: meda 669 files and MedalSocial-SDK 507 files, import `@medalsocial/meda/booking` | TimeScreen lives in meda. The SDK is a separate repo that imports it as a package. |
| 14-26 | The workspace query and its answer (WhenStep, TimeStep) | rustiphy indexes both folders as one graph. Ask it for the callers. Two functions in the SDK, with file and lines. One is in production code, one in tests. |
| 26-34 | Counters 2 and 191 | Version 0.1.5 finds 191 package links between these repos. Before 0.1.4 it found 2. |
| 34-42 | "It links what the code proves." and `cargo install rustiphy` | A call to a URL it cannot prove is reported as not linked. Try it on two of your own repos. |

### Title variants

1. Who calls this component in the other repo?
2. 191 links between two repos, 2 before
3. Find callers across two repositories

### Short description

I wrote rustiphy. This demo uses Medal-Social/meda and Medal-Social/MedalSocial-SDK. Both are public. I am not affiliated with them.

rustiphy 0.1.5 finds 191 package links between these two repos. Before 0.1.4 it found 2. The 18 HTTP calls with a run-time URL are reported as not linked.

`cargo install rustiphy` compiles for a few minutes. There is no prebuilt binary. Tested on Windows and Linux, not macOS.

https://github.com/truekiwwy/rustiphy

### Pinned first comment

Disclosure: I wrote rustiphy. The repos shown are Medal-Social/meda and Medal-Social/MedalSocial-SDK. They are public and I am not affiliated with them.

- 191 package links with 0.1.5, 2 before 0.1.4.
- 18 HTTP calls with a run-time URL are reported as not linked.
- Install: `cargo install rustiphy`. It compiles for a few minutes. No prebuilt binary.
- Tested on Windows and Linux, not macOS.
- https://github.com/truekiwwy/rustiphy

### Thumbnail

`sprint-01/out/cross-repo-thumb.png`: "Who breaks in the other repo?" with the single counter 191. It does not show the counter 2.

## Film 2: bounded

| Timecode | Screen | Voice-over |
|---|---|---|
| 0-6 | Title "Your agent greps a common word. Where does the output go?" | Your agent searches for a common word. The whole output lands in its context. |
| 6-16 | Raw rg output scrolling, counter to 76,764 tokens, 2,100 lines | In the zod repo, rg prints 2,100 lines for safeParse. That is 76,764 tokens. |
| 16-26 | search_code answer, 1,361 tokens, 50 matches, cut notice | search_code stops at 50 matches and says so. 1,361 tokens, and a partial answer. |
| 26-35 | 77 ms and 810 ms on microsoft/vscode src/, 14,262 files | On the vscode sources it takes 77 ms for a frequent pattern, 810 ms for one that is absent. |
| 35-45 | "Bounded is not complete." and install | Need the full list? Use rg. Need a first look that stays small? Use this. |

### Title variants

1. One grep, 76,764 tokens
2. A capped code search that says it is capped
3. When rg is too much for your agent, and when it is not

### Short description

I wrote rustiphy. On zod 43ef188, `rg` output for safeParse is 76,764 tokens (o200k). `search_code` returns the first 50 matches in 1,361 tokens. The answer is partial: it is a cap, not compression. Use rg when you need every match.

### Pinned first comment

Disclosure: I wrote rustiphy.

- Measured on zod 43ef188, tokens in o200k.
- `search_code` returns the first 50 matches, so the answer is partial. This is a cap, not compression.
- `rg | head -50` gives a similar cap.
- Use rg when you need every match.
- The nine tool definitions cost 1,441 tokens per session in 0.1.5.
- Commands: https://github.com/truekiwwy/rustiphy/blob/main/docs/CASE_STUDIES.md

Note before posting: this link works only once the branch is merged into main and pushed.

### Thumbnail

`sprint-01/out/bounded-thumb.png`: "One grep. How many tokens?" with 76,764 and 1,361.
