# PDF Engine and Rendering Library Selection

Type: research
Status: resolved

## Question

Which lightweight, high-performance native PDF library (C, C++, or Rust) best supports Covalence's requirements with minimal dependencies?

Evaluate candidates including **MuPDF**, **PDFium**, **Poppler**, and pure-Rust options (**pdf-rs / pdf-writer / lopdf / hayro**), specifically checking:

1. **Fast rasterization** (tile/region rendering for zoom + smooth scrolling on Wayland).
2. **Writing standard, universally readable PDFs** (flattening vector strokes, shapes, text boxes, and embedding invisible OCR text layers).
3. **Page geometry resizing** (cleanly expanding `MediaBox`/`CropBox` when exporting Margin Expansions without distorting original page content).
4. **Licensing, binary/closure size, NixOS packaging availability**, and ease of thin **Rust ↔ C/C++ FFI** integration.
5. **Preserving original content** (incremental updates vs. full rewrite + hidden original backup).

## Answer

Recommended **`PDFium` (BSD-3-Clause, minimal build w/o V8/XFA, ~6–8 MB stripped)** behind a single-threaded Rust/FFI worker seam (PDFium is globally non-thread-safe), optionally paired with **`lopdf` (MIT)** for low-level object/Sidecar/Original Backup manipulation. MuPDF is disqualified unless committing to AGPLv3 end-to-end; Poppler lacks authoring and pulls GLib/Cairo; pure-Rust PDF crates lack a complete render + edit combo today.

Full findings: [01-pdf-engine-and-rendering.md](../research/01-pdf-engine-and-rendering.md).
