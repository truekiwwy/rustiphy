# Public site

`site/` is now two pages: `index.html` and `security.html` (same header, footer and style, no script). Its files are `index.html`, `security.html`, `style.css`, `motion.js`, the search and sharing files listed in `Search and AI`, and `_headers` (response headers, for Cloudflare Pages; `site-docker/nginx.conf` repeats them, so change both together). No build step, no external resource. Preview it by opening `site/index.html`.

The scroll scenes (hero, `Three steps`, `Scale`, `Local CLI`, footer wordmark) are CSS keyframes on scroll timelines. `motion.js` (10,212 bytes, no dependency; keep it under 10,240) holds the plan tabs and the block captions of `Pricing`, the call graph of the hero, the stack and the cards of `Constant context`, the FAQ, the copy buttons of `Local CLI`, the star count of the footer, and the progress of the scenes, `--p`, in browsers without `animation-timeline`. The only request after the files of the page is `/stars.json`, on our own domain. It stores nothing. With reduced motion, or without the script, the page rests in its final flat state.

The scroll writes `transform`; the pointer, the keyboard and clicks write `translate`, or act on an inner layer. Keep them apart, or they fight. Every hover rule sits in `@media (hover: hover) and (pointer: fine)`, so nothing sticks after a tap. `Escape` closes whatever is pinned or open, except the FAQ.

In the hero graph, pointing at a box or focusing it lights its path to `enqueue`, and a click opens it in the inspector (name, role, file and line, signature). The signatures are in the `data-sig` attributes of `site/index.html`, copied from `rustiphy query enqueue --depth 1 --budget 900`: when that answer changes, update the boxes, the signatures and the gauge together. `start_sync` ends with `(S...` because the answer cuts it there: its `data-cut` attribute makes `style.css` add `truncated by query output`. Up to 720px, the inspector takes the place of the opposite list, so the window never grows.

The sections, one by one:

- `Three steps` is one scene, `.pipeline`, read from 0 to 1. A panel lights up at `--go`, when the amber link reaches it, and `--t0` and `--t1` give the part of the scene each element takes. Side by side, the scene runs while the top of the row crosses 16 to 60% of the window height. Stacked, up to 900px, it lasts as long as the pipeline is tall (`--k: 1`). The links belong to the row, not to the panels, so they stay joined. A pulse, off with reduced motion, runs along them at the end.
- `Constant context`: a click on a layer of the stack pins it and shows its file, its tokens and their ratio to the slice of 504 tokens. The names and tokens are in the `aria-label` of each `.hit`; the ratio is computed. `Next` reaches the layers that are thinner than a finger. A click on a card opens its proof, one at a time: tokens, build times, files and method, from the benchmark below.
- `Pricing`: pointing at a block names the plans that include it, pointing at another tab outlines the blocks it would light or put out, and the `Repositories` row makes the lit blocks rise. Only a click changes the plan. The caption relies on the order of the blocks: the last one drawn is block 1. Three cards say who takes what (solo, self-hosted, hosted). The tabs under them show the two hosted sizes.
- `Local CLI`: `Copy` takes the four commands, a click or `Enter` on a line takes that one. The prompts, the roles (`data-role`) and the word `copied` are drawn by CSS, so they are never copied.
- `FAQ`: native `details`. The script sets `.shut`, CSS animates the row of `.answer`, and `open` is removed once the row is flat, so it works the same in every browser.

The three isometric drawings (the stack in `Scale`, the blocks in `Pricing`, the footer wordmark) are inline SVG in one 30 degree projection. In `Pricing`, one block is one hosted repository: 10 for pro, 30 for team. Redraw them if the limits change. Each letter of the wordmark is its own group with its own SVG filter: under a mouse it ripples once and ends flat, with no script. Touch screens and `prefers-reduced-motion: reduce` leave it still.

Prices and limits repeat `crates/rustiphy-server/src/plan.rs`: change both together. `plan.rs` still has an internal `free` plan (1 repository, no hosted query), where an organization starts and where a cancellation leads. The public pages do not mention it. The slice shown at the top is a captured answer of `rustiphy query`, and the measurements are those of the README. The six files of the stack in `Scale` are drawn to scale from their o200k token counts, 28,710 in total, measured at commit `e0e9870`, listed in `style.css`; the counts of the six files and of the slice (504) belong to that commit, so measure them together again when these files change; the slice is drawn 3 times thicker, and the note under it says so.

The bars of `Constant context` come from `uv run benchmarks/overview_bench.py` (about 3 minutes; add a repository name for only one, or `--check` to measure nothing), at the commits pinned in the script: 6.02x on kalyz-portal (5,252 / 873 tokens, builds 4.1 s / 0.12 s), 30.95x on LLM-Surgeon (26,247 / 848, 19.2 s / 0.58 s) and 74.14x on mistral.rs (65,536 / 884, 107.2 s / 1.70 s). Until December 2026 the page showed a first local run: 29.31x on LLM-Surgeon, on a copy of 508 files that also held uncommitted ones (411 at the pinned commit), and 6.08x on kalyz-portal, a 1% gap that is not explained.

Never show 74.14x alone: it is the full report of graphify against a map capped at 900 tokens, on the only public repository of the three. On one symbol the gain is 1.4x to 2x.

On mistral.rs, graphify counts 1,699 files and rustiphy 1,647. They share 1,638. graphify adds 61 (58 JSON, TOML and YAML files, 2 minified bundles, 1 `.d.ts`), rustiphy adds 9 (4 Dockerfiles, 1 Makefile, 3 HTML pages, 1 `.pyi`).

When a figure changes, change it everywhere: the bars and widths (`style.css`), the proofs under the cards, the `Side by side` table and the notes of `index.html`, `llms.txt`, `README.md`, `docs/assets/slice-dark.svg` and `docs/assets/slice-light.svg`.

`Side by side` has two tables, and they name other products. Every fact of the first one and of the list under it was checked on their own sites in December 2026. The second one (other code graphs) was read in the repositories of the projects on 23 December 2026: graphify 0.9.132, codegraph 1.6.7, codebase-memory-mcp 0.13.0, GitNexus 1.6.12, Graphicle 0.1.27, graf 0.6.0. It gives no stars and no prices of others. Check the facts again, and change the date, before editing a line. Leave out what cannot be verified.

## Search and AI

- `<head>` of `index.html`: title, description, canonical, Open Graph, X card and one JSON-LD block (`Organization`, `WebSite`, `SoftwareApplication`, `SoftwareSourceCode`, `FAQPage`). The JSON-LD repeats the visible page: when a price or an answer of the FAQ changes, change both, word for word. No rating and no review. `sameAs` ties the site to GitHub, crates.io and docs.rs: list only addresses that answer 200. Never set `rustify` as an `alternateName`.
- `robots.txt` lets every crawler in, and names the AI ones. `sitemap.xml` lists both pages: update `lastmod` when their content changes.
- `llms.txt` is the summary for AI engines. It must agree with the page and with `README.md`.
- The last question of the FAQ and the note of `Local CLI` tell rustiphy from `rustify` and link its crates. Release 0.1.3 names the right repository and the site; 0.1.0 keeps the former name, `truekiwwy/rustify`, for good. What is left to do outside the site is in `docs/SEO_ACTION_PLAN.md`.
- `site-docker/nginx.conf` sends `http` visitors to `https` with a 301, from the `CF-Visitor` header of Cloudflare.
- `og-image.png` (1200 x 630) is for links to the site. `docs/assets/social-preview.png` (1280 x 640, the size GitHub asks for) is uploaded by hand in the settings of the repository.
- `favicon.svg`, `apple-touch-icon.png` and the banners are vector copies of `logo_rustiphy.webp`: a 20 unit grid, an amber square from 6 to 14 and three branches 1.5 wide. On a light ground the branches are ink blue, because the ice blue of the logo is not readable there.

After a content change:

- [ ] The JSON-LD parses and its FAQ equals the visible one
- [ ] The `?v=` values equal the hashes of the files
- [ ] No link to `issues/new`, no external request, no cookie
- [ ] No `[TODO: ...]` left: `rg -n "TODO:" site README.md`. The page must not be published before that
- [ ] Once online, check the card with a link preview tool and send the sitemap again in Google Search Console and Bing Webmaster Tools

## Publish

The page is self-hosted: a non-root Nginx container (`rustiphy-site`, built from `site-docker/`) on the Linux server, reached through the existing Cloudflare Tunnel `rustiphy-tunnel`. Cloudflare Pages is not used. The container publishes no host port and joins the Docker network `rustiphy-test_default`.

The tunnel is managed from the Cloudflare dashboard. In Zero Trust, the public hostname `rustiphy.xyz` points to `http://rustiphy-site:8080`. Do not touch `api.rustiphy.xyz`. Leave Web Analytics off: the footer says there are no trackers.

After editing `site/`, from the repository root:

```sh
ssh user@your-server 'mkdir -p rustiphy-site'
scp -r site site-docker user@your-server:rustiphy-site/
ssh user@your-server 'cd rustiphy-site && docker compose -f site-docker/compose.site.yml up -d --build'
```

A new file in `site/` must also be added to `site-docker/Dockerfile` and `site-docker/Dockerfile.dockerignore`, or it is not published.

`/stars.json` is the public answer of the GitHub API for the repository. Nginx asks for it at most once an hour, keeps the last good answer when GitHub fails, and sends nothing about the visitor. The browser only talks to `rustiphy.xyz`. When there is no answer, the footer shows no count. A host without this proxy, such as Cloudflare Pages, shows none either.

Cloudflare keeps `style.css`, `motion.js` and the images for up to 4 hours. When one of them changes, also change its `?v=` value in `site/index.html` (the first 8 characters of its SHA-256; `og-image.png` appears twice), or visitors get the new page with the old files. Current values: `style.css?v=9b400ba0`, `motion.js?v=2be5e6b9`, `og-image.png?v=e561dcca`, `favicon.svg?v=d7529493` and `apple-touch-icon.png?v=2a0b5ea0`. `security.html` uses the same values for the style and the icons.

## Hosted pilot

The hosted server is a free private pilot, 5 teams at most, the capacity of the server. Requests come by email, organizations are created by hand at `/admin` on pro or team. No payment during the pilot. Say that cards are accepted only after Polar has received and activated a real purchase in production: it has not yet.

Never link to a shared Polar checkout: a purchase without `org_id` activates nothing. Payments for one organization are created by `POST /api/billing/checkout`.

## Contact

The contact address is `contact@rustiphy.xyz`, used in `site/`, `README.md` and `site/llms.txt`. `security.html` also states the seller status, the hosting, the country, the disk encryption and the backup retention.

When a newer release is on crates.io, also update the install text of the page and of `README.md`.
