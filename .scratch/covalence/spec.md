# Covalence — Product & Architecture Specification (v1)

## 1. Vision & Goals

**Covalence** is a high-performance, minimal-dependency native desktop PDF editor built for **Linux Wayland** (NixOS-first, portable architecture for later OSes). It combines:

1. **Local OCR & blank-field detection** into editable **Fillable Fields**
2. **Vim-motion modal navigation** across fields and pages (with `p` for Pen mode)
3. **Native Wacom stylus & pad support** with pressure-sensitive pen, highlighter, partial/segment eraser, quick shapes, and drag-selection
4. **Seamless white Margin Expansions & inserted blank canvas pages** that resize exported PDF page dimensions
5. **Local-only MCP server** for live-synced AI document reading, **Proposed Fills**, **mind-map/diagram `propose_shapes`**, and an optional `:ask` command bound to a user-configured OpenAI-compatible HTTP endpoint

**Engineering invariants:**
- Zero Python runtime anywhere in app or build tooling.
- Prioritize minimal RAM, instant startup, low CPU/battery usage, and small Nix closure.
- Saved PDFs are always standard, universally readable PDFs — recipients never need Covalence.

---

## 2. Architecture & Technical Stack

See [ADR-0001](../../docs/adr/0001-direct-wayland-client-for-tablet-input.md) and [ADR-0002](../../docs/adr/0002-rust-core-with-trait-seams-for-pdf-and-ocr.md).

- **Core (Rust):** Wayland event loop, modal Vim state machine, document overlay model, unified undo/redo command log, MCP server, HTTP client for optional `:ask`.
- **Windowing & Tablet Input:** Direct **`wayland-client` + `smithay-client-toolkit` (SCTK) + `wayland-protocols` (`zwp_tablet_manager_v2`) + `xkbcommon`**. No `winit` (`winit` drops Wayland Wacom pressure/tilt/ExpressKeys).
- **Theming:** Parse system **`gtk-4.0`/`gtk-3.0` CSS color tokens** and **`xdg-desktop-portal` Settings** (dark/light + accent) directly in Rust — **no `libgtk-4` link**.
- **Rendering (`Canvas` trait):** Start with **`tiny-skia` + `wl_shm`** damage-rect blitting over cached PDF page tiles. Swap to **`wgpu` (Vulkan-only)** only if profiling shows HiDPI pan/zoom CPU bottlenecks.
- **PDF Engine (`PdfEngine` trait):** Default **`PDFium`** (BSD-3-Clause, V8/XFA disabled, ~6–8 MB stripped) serialized on a dedicated single-threaded background worker + **`lopdf`** (MIT) for low-level object/backup inspection. Verified by pre-build benchmark task.
- **OCR & CV (`OcrBackend` trait):** Lazy-loaded background worker so PDFs render immediately on open. Hybrid cascade:
  1. Digital PDF fast path (AcroForm + `FPDF_PAGEOBJ_PATH` + text runs `___`/`☐`).
  2. Deterministic **Leptonica** CV for scanned lines, dotted lines, empty boxes/table cells, checkboxes (with line subtraction before OCR).
  3. **`libtesseract` + `tessdata_fast`** default (~4 MB model, first-class nixpkgs); pluggable to benchmark `robertknight/ocrs` or optional ONNX (`PP-OCRv4/v5` / `CommonForms FFDNet-S`).
- **Packaging:** Native **`flake.nix`** with packages + **Home Manager module** (`homeManagerModules.default`), keeping platform layers decoupled for future OS support.

---

## 3. Performance Budgets (v1 Targets)

| Metric | Target |
| :--- | :--- |
| Cold startup to first frame | **< 50 ms** |
| Stroke-to-photon latency | **< 16 ms** (synced to `wl_surface::frame`) |
| Idle RAM (10-page PDF, OCR cached) | **< 80 MB** |
| First-time background scan (per page) | **< 1 s** (cached thereafter in Sidecar Overlay) |

---

## 4. Storage, Original Backup & Shareable PDF Export

- **Live shareable file:** `document.pdf` remains the normal readable PDF.
- **Hidden sibling directory:** `.covalence/` next to `document.pdf` holds:
  - **Original Backup:** `.covalence/document.pdf.orig.pdf` (unmodified source PDF).
  - **Sidecar Overlay:** compact **versioned binary format** (delta/packed vector strokes `[x, y, pressure, tilt]`, optional `zstd` compression) storing OCR output, Fillable Fields, strokes, shapes, Margin Expansions, inserted blank pages, and SHA-256 hashes of both Original Backup and last-exported PDF.
- **Save/Export baking (always rebuilt cleanly from Original Backup):**
  - Per-page `MediaBox`/`CropBox` expanded with seamless solid white background (**different page sizes per page allowed**).
  - Inserted blank canvas pages exported as standard blank PDF pages (with guides omitted unless export-guides is enabled).
  - Accepted Fillable Field text, vector pen strokes, highlighters (under text), and shapes baked as crisp PDF vector/text content.
  - Scanned pages receive invisible OCR text (`FPDF_TEXTRENDERMODE_INVISIBLE`).
  - Unaccepted **Proposed Fills** and proposed shapes stay **exclusively in the Sidecar Overlay** and never leak into shared PDFs.
- **External edit protection:** On reopen, compare SHA-256 hashes; warn and refuse silent overwrite on mismatch.

---

## 5. Fillable Field Model & Detection Lifecycle

- **Five v1 types:** Single-line Text, Multi-line Text Area, Table Cell, Checkbox, and Drawing/Math Box (optional hint; **pen works anywhere**, and Drawing/Math Boxes can also hold editable text).
- **Stable IDs & context:** Deterministic ID from `(page_index, quantized_bbox, field_type)` + attached nearest label (left for lines, right for checkboxes, header+row for table cells) and nearest preceding prompt/question heading.
- **Background scan:** Opens immediately; scans visible page first; shows a subtle statusline/toast notification when done (*"PDF scanned — N fields ready"*). Manual re-scan preserves user-created, edited, or deleted fields.
- **Manual overrides:** Add, move/resize, retype, split/merge, and delete/ignore any field.
- **Typography:** Baseline-aligned, auto-shrink with floor, word-wrap in multi-line boxes/cells; matches surrounding document font when detectable, with a config setting to force a fixed user default font.

---

## 6. Vim Modal Editing & Minimal UI

- **Minimal chrome:** PDF canvas + single thin GTK-themed statusline (mode, page `X/Y`, zoom, scan status, pending AI proposal count). Small floating **Pen mode palette** (colors, widths/brushes, shapes/forms) appears **only** in Pen mode.
- **Five modes:**
  - `Normal`: navigate fields and pages
  - `Insert`: `i`/`a`/`Enter` inside a Fillable Field (`Space` toggles Checkbox)
  - `Pen`: `p` from Normal mode (also auto-enters on Wacom pen tip down; `Esc`/Vim nav returns to Normal)
  - `Visual`/`Select`: `v` to select/move/resize/delete fields, strokes, or shapes
  - `Command`: `:` for save, export, expand, insert/move/delete page, rescan, `:copen`, `:ask`
- **Keybindings (Normal mode):**
  - `j` / `k` (and `Tab` / `Shift-Tab`): next / previous Fillable Field in reading order
  - `h` / `l`: horizontal field / table cell navigation
  - `J` / `K`: next / previous **page**
  - `gg` / `G`: first / last (with count e.g. `3G`)
  - `f`: Vimium-style hint labels for instant field jumps
  - `/`: search OCR text and field labels
  - `+` / `-` / `=`: zoom in / out / reset
  - `u` / `Ctrl-r`: unified undo / redo across all edit types
  - `]p` / `[p`, `ga`, `gr`, `:copen`: jump, accept, reject, and inspect all AI proposals in a quickfix-style review menu

---

## 7. Pen Input, Wacom Intuos S & Shapes

- **Tools:**
  - **Pen:** pressure-sensitive vector width (color + width presets).
  - **Highlighter:** translucent flat stroke drawn under text (color + width presets).
  - **Partial/Segment Eraser:** deletes only the intersected portion of strokes within the eraser radius (**never** deletes an entire stroke; width presets only).
  - **Quick Shapes:** Line, Arrow, Rectangle, Circle/Ellipse, Coordinate Axes/Grid (drag-to-place + `Shift`/hold snapping).
  - **Select (click/drag):** drags move strokes/figures only when **≥90%** of the object lies inside the selection rectangle.
- **Wacom Intuos S Pad ExpressKeys (all 4 remappable in config):**
  1. Undo
  2. Pen ↔ Eraser toggle
  3. Shape / Figure Picker
  4. Normal ↔ Pen mode toggle
- **Hover cursor:** lightweight preview of active tool, size, and color.

---

## 8. Margin Expansion & Inserted Blank Canvas Pages

- **Per-page Margin Expansion:** independent 4-side white padding via edge drag handles (drag out and in) or `:expand` / `:expand-all`.
- **Optional canvas settings:**
  - **Auto-expand:** automatically add white padding when a user-created text box spans past the page edge.
  - **Side-canvas ("double page") mode:** automatically reserve configurable blank drawing space on the left or right of every page.
- **Seamless appearance:** **No dashed border** marking the old page edge — clean solid white in both editor and exported PDF.
- **Inserted blank pages:** `:new-page [HxW]` / `:new-page-before [HxW]` (and MCP `insert_blank_page` with optional `height`/`width`), defaulting to adjacent page dimensions, with optional guides (blank / dot grid / ruled / graph — editor-only by default, optionally exported).
- **Page safety:** Inserted blank pages can be reordered/deleted (`:move-page`, `:del-page`); **original PDF pages stay protected**.

---

## 9. Local MCP Server, Review UX & Security

- **Transport:** `covalence --mcp` (stdio) attaching to the live GUI over `$XDG_RUNTIME_DIR/covalence.sock` (live-synced with human edits), falling back to headless Sidecar Overlay mode when no GUI is running. **Strictly local-only.**
- **Security setting (3 states):** `never` (**default**), `this_document`, or `always`.
- **Tools (compact, page-scoped by default to protect context windows):**
  - `get_document_overview`
  - `get_page_context(page)`
  - `search_document(query)`
  - `propose_fills(fills[])`
  - `propose_shapes(shapes[])` — structured vector primitives including labeled boxes/nodes, **connected arrows/connectors for mind maps & diagrams** (draw.io MCP style), highlights, and math/plot axes (never raw freehand scribbles)
  - `insert_blank_page(after_page, height?, width?)`
  - `trigger_scan(page?)`
- **Human-in-the-loop safety:** Proposals show with GTK accent tint + dashed underline, reviewed via `]p`/`[p`, `ga`/`gr`, `i`, and the **`:copen` quickfix-style menu**. Agents may **never** bake proposals into the saved PDF or delete pages/content without explicit human permission.
- **Optional `:ask <pages> <prompt>`:** calls a user-configured OpenAI-compatible HTTP endpoint using the same internal tool layer (no bundled LLM).

---

## 10. Unified Undo/Redo

Single in-memory command-log stack (`u` / `Ctrl-r`, Wacom ExpressKey #1) using compact inverse deltas covering Fillable Field text, field geometry, partial eraser splits, pen strokes, shapes, Margin Expansions, inserted pages, and accepted/rejected AI proposals.

---

## 11. Pre-Build Open Item

- Run [Benchmark PDF Rendering and OCR/CV Backends](issues/09-pdf-and-ocr-benchmark-spike.md) on real school worksheets to verify `PDFium` vs pure-Rust rendering and `libtesseract` vs `ocrs` (and optional ONNX) accuracy/footprint before locking final Nix dependencies.
