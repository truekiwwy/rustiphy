# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

One self-contained HTML file (`crates/rustiphy-cli/assets/viewer.html`) with inline CSS and vanilla JS, embedded in
the `rustiphy` binary with `include_str!` and served by `rustiphy view` on 127.0.0.1. No build
step, no npm, no CDN: it must work fully offline.

## Users

A developer who lets AI coding agents (Claude Code, Codex CLI, OpenCode) work in a repository and
wants to check what those agents receive: search a symbol, see the exact slice an agent would get,
its token cost, and its callers and callees. The architecture map is supporting context, not the
main job.

## Product Purpose

rustiphy turns a repository into a deterministic code graph and serves agents the smallest
context that answers their question, measured in real tokens. The viewer makes that context
visible and verifiable to the human in charge.

## Positioning

The viewer shows the same bytes the MCP tools return: slices come from the same slicer, with the
same token budget and the exact o200k token count, not an approximation.

## Operating Context

Opened from a terminal next to an editor and an agent session, usually on the repository being
worked on. Repositories up to about 10,000 nodes must stay fluid; larger ones are out of the
default target.

## Capabilities and Constraints

- Data: `GET /api/graph` (nodes, edges, communities, summaries, totals) and
  `GET /api/slice?seed=&depth=&budget=` (DSL, exact tokens, node ids, truncated count).
- Node kinds: file, mod, fn, method, struct, class, enum, trait, iface, type.
- Edge kinds: contains, calls, imports, implements, inherits.
- Summaries exist only when `rustiphy enrich` ran with a local LLM; the page must read well without them.
- Read-only: the viewer never edits code or the index.

## Evidence on Hand

No screenshots, users or metrics to quote. Do not invent any.

## Product Principles

- Show what the agent gets, exactly: same slicer, same budget, same token count.
- The search box is the front door; the map orients, it does not decorate.
- Stay fast on real repositories: never draw what the viewer cannot read.
- Everything works offline and without an LLM.
