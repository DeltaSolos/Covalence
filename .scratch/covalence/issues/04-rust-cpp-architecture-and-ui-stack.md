# Rust / C++ Architecture Boundary and UI Stack

Type: grilling
Status: resolved
Blocked by: 01, 02

## Question

Using the findings from the PDF engine and Wayland GUI/tablet research tickets, lock the core technical stack for Covalence:

1. Exact **Rust ↔ C/C++ boundary**: what lives in Rust vs. native C/C++, and how is the FFI layer structured (static link vs. shared lib, build system, error handling)?
2. Chosen **PDF engine** and **GUI/rendering stack** (with Wacom Intuos S Wayland support confirmed).
3. Record the major irreversible trade-offs as ADRs under `docs/adr/`.

## Answer

Locked:
1. **Rust core + thin C/C++ seams**: `PdfEngine` (default PDFium BSD-3-Clause, V8/XFA disabled, single-threaded worker + `lopdf` helper), `Canvas` (start with `tiny-skia` + `wl_shm`, `wgpu` Vulkan-only behind the same trait if profiling justifies), and `OcrBackend` (lazy-loaded background worker so the PDF opens immediately while detection runs and caches results; pluggable to compare `libtesseract`, `ocrs`, and optional `PP-OCR`/ONNX).
2. **Direct Wayland client + GTK color tokens**: `wayland-client` + SCTK + `zwp_tablet_manager_v2` + `xkbcommon` with zero `winit`/GTK runtime dependency; system colors read directly from `gtk-4.0`/`gtk-3.0` CSS and `xdg-desktop-portal` Settings.
3. Recorded in [ADR-0001](../../../docs/adr/0001-direct-wayland-client-for-tablet-input.md) and [ADR-0002](../../../docs/adr/0002-rust-core-with-trait-seams-for-pdf-and-ocr.md).
4. Graduated follow-up tickets for PDF/OCR benchmarking and pen/Wacom pad ergonomics.
