---
version: 1
slug: "assets-viewer-html"
primary_target: "assets/viewer.html"
related_targets: []
---

# Surface brief: assets/viewer.html (rustiphy view)

Mode: Operate. Build path: code-led (Operate surface, no image generation).

Audience and job: a developer checking what AI agents receive from rustiphy. Search a symbol, read its slice (exact o200k tokens against a budget), its callers and callees. The map orients.

Constraints: single offline HTML file, vanilla JS, canvas 2D, no CDN; up to ~10k nodes fluid; data from /api/graph and /api/slice; dark and light via prefers-color-scheme; read-only.

## Direction contract

THESIS: The code graph as a measured drawing; every slice is dimensioned in tokens like a part on a drawing. Refuses the grey force-directed graph with a blue accent.

OWN-WORLD: Dark scheme is cyanotype: Prussian blue ground, pale blue-white hairlines and text, one amber for selection and the slice. Light scheme is diazo whiteprint: cool blue-white paper (#f2f5f8; a warm paper was rejected by the detector as the cream default), Prussian blue line and text, a deeper amber for contrast. Single-weight hairlines, no shadows, no gradients, controls drawn as hairlines too. Section heads are small tracked uppercase labels in the system sans (amended: no embedded condensed face, to keep the single offline file free of third-party font assets); system sans for content, monospace for ids, locations, signatures and token figures.

STORY: The visitor types a symbol, picks it, sees where it lives and what touches it, previews the exact slice an agent would get, adjusts the budget, copies the slice or the CLI command.

FIRST VIEWPORT: Left rail 280px: search field first with results under it, kind and community filters, ranked hub roster (kind, name, degree, file). Center: canvas with a force-directed graph where linked symbols cluster by community, labelled like sheets; all links drawn faintly, the selection's links in amber. Right panel 380px as a title block: id, file:line, kind, signature, summary, callers, callees, then the slice preview. Signature move: the token budget drawn as a drafting dimension line with arrowheads and a live exact readout (used / budget) that redraws as the budget slider moves.

FORM: Blueprint / Whiteprint, grounded candidate 4 of 7. Raises: fixed registration from the botanical folio (positions never move on filter); ground-only separation from the zoo guide map; ranked roster with identical furniture from the goods catalog; live readout from the type specimen. seed:ab84bb4d05a2e6af

FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance
