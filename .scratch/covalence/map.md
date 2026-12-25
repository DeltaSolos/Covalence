# Wayfinder Map: Covalence

## Destination

A locked product and architecture specification ([spec.md](spec.md), [GLOSSARY.md](../../GLOSSARY.md), and ADRs) for **Covalence**: a high-performance, minimal-dependency native desktop PDF editor (Rust + native C++, Linux/Wayland & NixOS-first) combining local OCR & blank-field detection, Vim-motion navigation across Fillable Fields, pressure-sensitive pen drawing & quick shapes, expandable blank margins & inserted canvas pages, and a local MCP server for AI-assisted document reading, filling, and diagramming.

## Notes

- **Domain**: Native desktop PDF editing, local OCR/CV, Wayland stylus input, MCP tooling.
- **Skills to consult**: `grilling` and `domain-modeling` for grilling tickets; `research` for research tickets.
- **Standing engineering preferences**:
  - Prioritize runtime efficiency, instant startup, low RAM/CPU usage, and minimal dependencies.
  - **No Python** in the application or tooling.
  - **Rust core** (app state, UI shell, modal editing, MCP server) + thin **native C/C++ FFI** where it clearly wins (PDF engine, OCR, CV kernels).
- **Environment facts**:
  - Linux session: **Wayland** (`WAYLAND_DISPLAY=wayland-0`, XWayland `DISPLAY=:0`).
  - Connected pen hardware: **Wacom Intuos S Pen** and **Wacom Intuos S Pad** (detected in `/proc/bus/input/devices`).
- **Save & share requirement**: Saving must produce a standard, universally readable PDF (shareable with people who do not have Covalence). Keep a hidden backup of the original PDF plus a hidden sidecar file for metadata that cannot live natively in the PDF.
- **AI / MCP requirement**: Local-first OCR/detection; external AI agents interact via a local **MCP server** that sees document context (past content/values + empty Fillable Fields) and writes reviewable **Proposed Fills**.
- **Planning rule**: Plan, don't build — resolve decisions into tickets/ADRs/spec.

## Decisions so far

<!-- the index: one line per closed ticket, enough to judge relevance, then zoom the link for the detail the ticket holds -->

- [PDF Engine and Rendering Library Selection](issues/01-pdf-engine-and-rendering.md): **`PDFium`** (BSD-3-Clause, V8/XFA disabled, ~6–8 MB) on a single-threaded worker seam, optionally paired with `lopdf` for low-level object/Sidecar tasks.
- [GUI Toolkit and Wayland Tablet Input Stack](issues/02-gui-toolkit-and-wayland-tablet.md): Direct **`wayland-client` + SCTK + `zwp_tablet_manager_v2` + `xkbcommon`** with `tiny-skia` + `wl_shm` (optional `wgpu` later); `winit`-based GUIs still drop Wayland Wacom pressure/tilt/pad events.
- [Local OCR and Blank-Field Detection Pipeline](issues/03-local-ocr-and-blank-detection.md): Hybrid cascade — digital PDF fast path first, then Leptonica CV + `libtesseract` (`tessdata_fast`, ~4 MB) by default; `ocrs` / ONNX Runtime kept optional.
- [Rust / C++ Architecture Boundary and UI Stack](issues/04-rust-cpp-architecture-and-ui-stack.md): Rust core + `PdfEngine`/`Canvas`/`OcrBackend` trait seams; direct `wayland-client` + `zwp_tablet_manager_v2` + `tiny-skia` (`wl_shm`) + GTK CSS/portal color reading ([ADR-0001](../../docs/adr/0001-direct-wayland-client-for-tablet-input.md), [ADR-0002](../../docs/adr/0002-rust-core-with-trait-seams-for-pdf-and-ocr.md)).
- [Storage Format, Original Backup, and Shareable PDF Export](issues/05-storage-format-and-pdf-export.md): Hidden sibling `.covalence/` with `.orig.pdf` backup + compact versioned binary sidecar; bake from backup on save (per-page white Margin Expansions, inserted blank pages, vectors, invisible OCR); exclude unaccepted Proposed Fills; SHA-256 tamper check.
- [Fillable Field Model and Detection Pipeline](issues/06-fillable-field-and-ocr-pipeline.md): 5 field types (pen works anywhere); deterministic IDs + label/prompt context; instant open + background scan with completion notice + caching; full manual overrides.
- [Vim Motions and Minimal Editing UX](issues/07-vim-motions-and-editing-model.md): 5 modes (`p` → Pen); `j`/`k`/`h`/`l` field nav, `J`/`K` page nav, `f` hints, `/` search; canvas + thin GTK statusline + floating Pen palette; doc-matching font with user override setting.
- [Local MCP Server Protocol and Review UX](issues/08-mcp-server-protocol-and-review-ux.md): `covalence --mcp` (stdio ↔ Unix socket / headless); live-synced tools incl. structured `propose_shapes` (with mind-map nodes + connected arrows + `insert_blank_page`); `:copen`-style review list + `]p`/`[p`/`ga`/`gr`; optional `:ask` OpenAI-compatible endpoint.
- [Pen Toolset Ergonomics and Wacom Intuos S Pad Bindings](issues/10-pen-toolset-and-wacom-pad-bindings.md): Pen + Highlighter + **partial/segment Eraser**; Wacom Intuos S 4 ExpressKeys defaults; shapes + **≥90% containment** drag-select; auto-Pen on tip down + hover cursor.
- [Margin Expansion, Inserted Canvas Pages, and Resizing UX](issues/11-margin-expansion-and-inserted-pages.md): 4-side drag/command expansion + auto-expand & side-canvas settings; seamless white (no dashed border); `:new-page [HxW]` + guides; original pages protected & MCP requires explicit permission to delete.
- Finalized in [spec.md](spec.md): unified inverse-delta undo/redo (`u`/`Ctrl-r`), performance budgets (`<50ms` start, `<16ms` stroke, `<80MB` RAM, `<1s/page` scan) + Nix flake & Home Manager module, and 3-state local-only MCP policy (`never` default / `this_document` / `always`).
- [Benchmark PDF Rendering and OCR/CV Backends](issues/09-pdf-and-ocr-benchmark-spike.md): **PDFium 8110** locked (4.9 MB vs MuPDF 52 MB, 6.58 ms cold, 0.22 ms tile, 0.010 ms obj scan); **Leptonica** (9.45 ms) + **Tesseract 5.5.5** (258 ms total) locked with idle teardown/worker to keep RSS <80 MB.

## Not yet specified

_None — every ticket and fog item on this map is resolved. Ready to build from [spec.md](spec.md)._

## Out of scope

- Cloud-hosted OCR, cloud sync, or real-time multi-user collaboration.
- Full word-processor reflow editing of existing PDF body text (editing targets Fillable Fields, overlays, pen strokes, and shapes).
- Mobile OS (iOS/Android) builds and web/WASM ports in v1.
- Bundled local LLM inference engine (AI reasoning lives outside Covalence and connects via the local MCP server).
