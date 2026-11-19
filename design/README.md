# Optimus — GUI Design Sandbox

A folder for designing the Optimus interface **from scratch** — plain HTML + CSS only.
No React, no Vite, no build step. The design files themselves contain **no JavaScript**.

## Direction

**Clean light "SaaS"** — light surfaces, soft shadows, one indigo accent, generous
whitespace. Reads modern, calm and trustworthy. This is a fresh visual language and is
*not* a copy of the current dark dashboard in `src/`.

## What's here

| File | Purpose |
|------|---------|
| `index.html` | **Review board** — every screen embedded + brand preview |
| `upload.html` | **01 · Upload** — first-run state: drop zone, recent, samples |
| `hero.html` | **02 · Extraction workspace** — document + extracted data |
| `brand.html` | **03 · Brand sheet** — mark, app icon, sizes, before/after |
| `tokens.css` | Design tokens — color, type, spacing, radii, shadows |
| `components.css` | Reusable primitives — buttons, chips, cards, tables, switch |
| `app.css` | **Shared app shell** — artboard, sidebar, topbar |
| `hero.css` | Hero-screen layout + the document page's scoped "paper" palette |
| `theme-dark.css` | **Dark theme** — a token override keyed off the switch |
| `brand/app-icon.svg` | App icon, 2048 master — dark/azure tile |
| `brand/app-icon-light.svg` | App icon, 2048 master — light/white tile |
| `brand/mark.svg` | Bare glyph, inherits `currentColor` |
| `README.md` | This file |

The dev server that serves all of this lives **outside** the folder, at
`../tools/design-dev.ts`, so the design stays pure markup.

## Run it

```sh
make design
# or
bun tools/design-dev.ts
# or
PORT=4000 bun tools/design-dev.ts
```

→ **http://localhost:5173**

`tools/design-dev.ts` is a ~140-line dependency-free Bun static server with **live reload**:
it injects a tiny EventSource client into HTML responses and a `fs.watch` over `design/`
pushes a reload whenever a file changes. Save a token, the browser refreshes itself. No
bundler, no HMR runtime in your markup — the reload client exists only in the served
response, never on disk.

You can still just double-click `index.html` or `hero.html`; everything works from the
filesystem too (minus live reload).

The screen is drawn inside a fixed **1440 × 900** "frame" on a canvas, so it reads like a
Figma artboard. The frame is the viewport target — it is not a responsive layout.

## Screens

Three screens, all sharing `tokens.css` → `components.css` → `app.css`. Only the middle
layer (the screen CSS) differs, so the chrome never drifts between them.

**01 · `upload.html` — first run.** The entry point and the only screen with no data.
A large dashed drop zone carries the page (browse / paste-a-path, size limit, and a
"processed locally, never uploaded" reassurance — it's a desktop app). Below it: **Recent**
(last three documents with status chips — cached, new, needs-OCR) and **Try a sample**
(four one-click document types), then a four-step strip mirroring the pipeline. The whole
thing is sized to sit inside the 1440 × 900 frame without scrolling.

**02 · `hero.html` — extraction workspace.** The screen that matters most: document on the
left, extracted structure on the right, pipeline that produced it on top. See below.

**03 · `brand.html` — brand sheet.** Mark, app icon, sizes, before/after.

## The hero screen

**Extraction workspace** — the moment that matters most in the product: a document on the
left, its extracted structure on the right, and the pipeline that produced it on top.

```
┌──────────┬─────────────────────────────────────────────────────────┐
│          │  topbar · document · status · actions · theme switch    │
│ sidebar  ├─────────────────────────────────────────────────────────┤
│  nav     │  pipeline strip · Ingest → Schema → Compile → Extract   │
│          ├──────────────────────────────┬──────────────────────────┤
│          │  document viewer             │  extracted data          │
│          │  page + field highlights     │  key fields · line items │
│          │  + colour legend             │  + export actions        │
└──────────┴──────────────────────────────┴──────────────────────────┘
```

Design intent:
- **Document stays visible.** Extraction is only credible when you can see where each
  value came from. The page never scrolls away.
- **Colour-coded highlights** map back to the field legend, so provenance is glanceable.
- **Traceable pipeline** lives in one thin strip — proof the run was fast and cached.
- **Output is first-class**, not a debug view: fields, line items and raw JSON.

## Themes

The switch in the **top-right of the topbar** flips light ↔ dark, animated (knob springs
across, sun and moon rotate and cross-fade, the track takes a soft accent wash). It is pure
CSS — a visually-hidden checkbox plus `:has()`:

```css
:root:has(#theme-switch:checked) { /* dark tokens */ }
```

No JavaScript, no framework, no flash of wrong theme on toggle. For a **static dark page**,
put `class="theme-dark"` on `<html>` instead — both selectors are declared together in
`theme-dark.css`.

Order matters: the theme file must come **after** `hero.css`, because `hero.css` sets the
document page's scoped palette and would otherwise win on equal specificity.

**The document page is a special case.** Real PDFs are white, but a bright sheet in a dark
app is harsh. So the page carries its own scoped palette on `.doc-page`, and each theme
decides what "paper" means:

| Theme | Paper | Rationale |
|-------|-------|-----------|
| Light | White `#fff` with light highlights | Faithful to ink on paper |
| Dark | Dimmed sheet `#161e2e` with pastel highlights | Night-mode reader; keeps dark mode actually dark |

That is the one place a theme reaches past tokens. Everything else — chrome, sidebar,
viewer, inspector — is pure token substitution, so a new theme is genuinely one file.

## Brand mark

The old mark was three stacked chevrons on a gradient tile — generic, and it said "layers"
rather than anything about the product. The new mark is a **bot with a face**: a finned helmet,
a crest, angled eyes and a mouth vent.

**Character, not a copy.** The crest, swept side fins and tilted eyes are ours — they build a
distinct silhouette and a face you remember. What we deliberately don't borrow is any existing
robot's actual face, helmet shape or colour livery, so it stays an original mark rather than a
reproduction. The fins carry the silhouette once the face is too small to read.

**Line art.** The mark is drawn, not filled: thick round-capped strokes on a 32-unit grid
(`stroke-width: 2.1`), no solid shapes — even the eyes are hollow outlined shapes, so the tile
colour reads through them. It inherits `currentColor`.

**Centred, and at resolution.** The grid is built so the *composition's* bounding box — crest
tip to chin, fin tip to fin tip — is centred on the tile, instead of centring the head and
letting the crest push it high. App icons ship as a **2048 master** (`brand/app-icon*.svg`);
the `<img>` sizes them down, so they stay crisp on any display.

- `brand/app-icon.svg` — 2048 master, **dark**: azure gradient (#38bdf8 → #0ea5e9 → #0284c7), white line-art glyph.
- `brand/app-icon-light.svg` — 2048 master, **light**: white tile, azure line-art glyph (#0284c7), hairline ring.
- `brand/mark.svg` — the bare glyph for the sidebar and anywhere it inherits colour.
- `brand.html` — size ladder (96 → 16) for both tiles, light/dark glyph, before/after.

The tile is themed, not hard-coded: `--brand-bg`, `--brand-fg`, `--brand-ring` and
`--brand-sheen` in `tokens.css` are overridden in `theme-dark.css`, so the light-mode tile is
**white with an azure glyph** and dark mode keeps the gradient. One token block per theme.

## Conventions

- Tokens come **only** from `tokens.css`. If a value isn't a token, it's a one-off — worth a look.
- Component classes live in `components.css`; page layout lives in `hero.css`.
- No JS in the design: disclosure uses native `<details>`, the theme uses `:has()`, active
  states are baked into the markup.
- Mono font is used for **data values**, sans for **labels and prose**.

## Next steps (not built yet)

1. Wire the sidebar's other destinations as sibling frames: Library, Schemas, Pipelines.
2. The drag-over state of the drop zone, plus the "file picked" state before ingest starts.
3. A light-paper option for dark mode (invert toggle) — the scoping already supports it.
4. Tighten the inspector so the line-items table peeks above the fold.
