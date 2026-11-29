---
name: rustiphy
description: Code graph viewer drawn as a measured blueprint, dark cyanotype or light whiteprint.
colors:
  cyanotype-ground: "#123d6a"
  cyanotype-panel: "#0f355d"
  cyanotype-field: "#0c2f53"
  cyanotype-line: "#cfe2f7"
  cyanotype-muted: "#9dbde0"
  slice-amber: "#f2c14e"
  on-amber-dark: "#10263f"
  whiteprint-ground: "#f2f5f8"
  whiteprint-panel: "#e8edf3"
  whiteprint-field: "#fbfcfd"
  whiteprint-ink: "#1b3f73"
  whiteprint-muted: "#4a6a96"
  slice-amber-deep: "#9a6400"
  amber-ink: "#8a5600"
typography:
  title:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, Helvetica Neue, Arial, sans-serif"
    fontSize: "18px"
    fontWeight: 650
    lineHeight: 1.45
  headline:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, Helvetica Neue, Arial, sans-serif"
    fontSize: "15px"
    fontWeight: 650
  body:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, Helvetica Neue, Arial, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.45
  label:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, Helvetica Neue, Arial, sans-serif"
    fontSize: "11px"
    fontWeight: 650
    letterSpacing: "0.1em"
  code:
    fontFamily: "ui-monospace, Cascadia Mono, SF Mono, Menlo, Consolas, monospace"
    fontSize: "12.5px"
    fontWeight: 400
    fontFeature: "tnum"
rounded:
  none: "0px"
  sm: "3px"
spacing:
  hairline: "1px"
  xs: "4px"
  sm: "8px"
  md: "16px"
  lg: "26px"
components:
  button-primary:
    backgroundColor: "{colors.slice-amber}"
    textColor: "{colors.on-amber-dark}"
    rounded: "{rounded.sm}"
    padding: "6px 12px"
  button-secondary:
    backgroundColor: "{colors.cyanotype-panel}"
    textColor: "{colors.cyanotype-line}"
    rounded: "{rounded.sm}"
    padding: "6px 12px"
  input-field:
    backgroundColor: "{colors.cyanotype-field}"
    textColor: "{colors.cyanotype-line}"
    rounded: "{rounded.sm}"
    padding: "8px 10px"
  range-thumb:
    backgroundColor: "{colors.slice-amber}"
    rounded: "{rounded.none}"
    width: "3px"
    height: "14px"
---

# Design System: rustiphy

## Overview

**Creative North Star: "The Measured Drawing"**

rustiphy shows a repository the way a draughtsman shows a part: on a drawing sheet, in one line weight, with every quantity that matters dimensioned. The dark scheme is a cyanotype (Prussian blue ground, pale blue-white linework), the light scheme its diazo successor, the whiteprint (cool blue-white paper, blue ink). Both carry the same single amber, reserved for what an AI agent actually receives.

The screen is a working tool first: a search-first rail, the drawing in the middle, and an inspector set as a drawing title block. Density is high and calm; nothing floats, glows or casts a shadow. The world shows through palette, hairlines, sheet-title labels and one signature move, the token budget drawn as a dimension line.

**Key Characteristics:**
- One line weight (1px) for every rule, border, grid line and control track.
- Amber means "in the agent's slice or selected", never decoration.
- Communities are organic clusters shaped by real links, at fixed positions.
- Measurements (ids, locations, signatures, token counts) are set in monospace with tabular figures.

## Colors

A two-ink drawing per scheme, plus one reserved amber.

### Primary
- **Slice Amber** (`slice-amber` dark, `slice-amber-deep` light): the selected symbol, its edges and name, the rings around nodes in the slice, the used share of the dimension line, the range cursor, the primary button. The deeper light value keeps white text at about 5:1 and the rings above 3:1 on paper.
- **Amber Ink** (`amber-ink`): error and warning text in the light scheme, where the bright amber would fail text contrast.

### Neutral
- **Cyanotype Ground** (`cyanotype-ground`): the drawing sheet in the dark scheme.
- **Cyanotype Panel** (`cyanotype-panel`) and **Field** (`cyanotype-field`): rail, inspector and inputs, one tonal step from the sheet.
- **Cyanotype Line** (`cyanotype-line`): text, node marks and linework; **Cyanotype Muted** (`cyanotype-muted`): labels, paths, secondary text (about 5:1 on the ground).
- **Whiteprint Ground / Panel / Field / Ink / Muted**: the same roles on paper in the light scheme. The paper is deliberately cool; a warm cream was rejected as the generic default.
- Seams and the sheet grid are the line colour at low alpha (22% for seams, 5% and 10% for minor and major grid lines).

### Named Rules
**The Reserved Amber Rule.** Amber marks the selection and the slice and nothing else. If a third meaning needs colour, it is not amber.

**The Two Inks Rule.** Each scheme has one ground and one ink; hierarchy comes from tone steps and weight, not from new hues.

## Typography

**Body Font:** system sans (system-ui with platform fallbacks)
**Label/Mono Font:** ui-monospace (Cascadia Mono, SF Mono, Menlo, Consolas)

**Character:** a plain, legible sans for prose and names; a monospace for anything that is measured or copied. Section heads are small tracked capitals, like the lettering on a title block.

### Hierarchy
- **Title** (650, 18px): the selected symbol's name at the top of the inspector.
- **Headline** (650, 15px): the repository name in the rail.
- **Body** (400, 14px, 1.45): summaries, hints, list names.
- **Label** (650, 11px, 0.1em, uppercase): section heads, title-block field names, community titles on the canvas.
- **Code** (400, 12.5px, tabular figures): ids, file:line, signatures, slice DSL (11.5px), token readouts.

### Named Rules
**The Measured Mono Rule.** Monospace is for values an agent or a developer would copy or compare: ids, locations, signatures, counts. Never for decoration.

## Layout

Three columns on desktop: a 290px rail (search, filters, hub roster), the drawing, a 390px inspector. The rail and inspector scroll on their own; the drawing fills the rest. From 1100px down the inspector moves under the drawing and the rail shares the drawing's height (min(70vh, 720px)); from 720px down everything stacks, the drawing is capped at min(60vh, 560px) and the hub roster starts collapsed.

Spacing runs on a small scale: 4px inside rows, 8px between controls, 16 to 18px of panel padding, 26px above a section head and 8px below it.

The drawing itself is deterministic: a seeded force-directed layout places communities by the links between them, then pulls each node toward its linked neighbours and, softly, toward its community. Node size follows degree; hubs carry a faint halo. Filters dim or hide marks but never move them. Names appear by zoom level: community titles when far, hubs and the slice at middle range, every symbol up close.

### Named Rules
**The Fixed Registration Rule.** A node keeps its position across reloads and filters. Change what is shown, never where it is.

## Elevation & Depth

Flat. There are no shadows; depth is one tonal step between the sheet and the panels, and 1px seams between regions. Text over the drawing (community titles, node names) sits on a plate of ground colour or a ground-coloured halo, never on a shadow.

## Shapes

Square drawing language: 3px corners on fields and buttons, square corners on the title block, the range cursor and node marks for types. Node marks follow a three-symbol legend: filled circles for functions and methods, filled squares for types, open rings for files and modules.

## Components

### Buttons
- **Shape:** gently squared (3px).
- **Primary:** amber ground with dark (or white, in light) text, 600 weight; used once per panel, for "Copy slice".
- **Secondary:** panel ground with a seam border; the border takes the line colour on hover.
- **Focus:** 2px amber outline, 2px offset, on every control.

### Inputs / Fields
- **Style:** field ground, 1px seam border, 3px corners, placeholder in the muted ink.
- **Range:** a 1px line-colour track and a 3x14px amber cursor with square ends, so the control reads as part of the drawing.

### Lists
- **Rows:** kind in small mono, name in body, a right-aligned mono figure (degree or edge kind), the path on a second line held 1px under its name; rows divided by seams.

### Title Block (signature)
- The inspector's identity table: uppercase field names in a fixed left column, mono values, every cell ruled with 1px seams.

### Dimension Line (signature)
- The token budget drawn as a drafting dimension: extension lines at both ends, arrowheads, the exact count above ("699 / 1500 tokens") and the nodes kept and left out below. The used share fills in amber and travels (220ms, exponential ease-out) when a new measurement arrives. While a measurement is pending the count shows "-", never a stale number.

## Do's and Don'ts

### Do:
- **Do** keep every rule, border, track and grid line at 1px.
- **Do** reserve amber for the selection and the slice.
- **Do** set ids, locations, signatures and token counts in monospace with tabular figures.
- **Do** keep node positions fixed when filters change.
- **Do** show an exact count or no count: "-" while measuring.

### Don't:
- **Don't** add shadows, gradients, glow or blur.
- **Don't** use a warm cream paper for the light scheme.
- **Don't** draw every edge at once; edges appear around the selection only.
- **Don't** put labels above headings or invent decorative section numbers.
