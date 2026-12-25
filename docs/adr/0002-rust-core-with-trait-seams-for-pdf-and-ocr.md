# Rust Core with Thin C/C++ Seams for PDF, Canvas, and OCR

Rust owns the application core, Wayland window/input loop, modal Vim state machine, document overlay state, and local MCP server. Heavy native capabilities sit behind three internal traits on background workers: `PdfEngine` (defaulting to single-threaded PDFium BSD-3-Clause, V8/XFA disabled, paired with `lopdf` for low-level object/backup tasks), `Canvas` (starting with `tiny-skia` + `wl_shm` damage-rect blitting, swappable to `wgpu` Vulkan-only if profiling demands), and `OcrBackend` (lazy-loaded background worker so documents render immediately while detection runs and caches).

- **Considered Options**:
  - MuPDF: deferred/rejected for default because AGPLv3 constrains licensing and MCP distribution unless Covalence commits to AGPLv3 end-to-end.
  - Poppler: rejected due to GLib/Cairo dependencies and weak authoring API.
  - Pure-Rust PDF/GUI stacks: not yet complete for both fast mature rendering and read-modify-write editing.
- **Consequences**: PDFium calls must be serialized on a single worker thread; all three engines remain swappable after real-world benchmarking.
