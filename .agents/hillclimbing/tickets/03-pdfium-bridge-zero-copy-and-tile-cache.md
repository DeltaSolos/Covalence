# 03 — PDFium Double-Buffered Tile Renders, Missing FPDF_PAGE Cache, Per-Char Font Allocs & TileCache Bloat

- **Branch:** `opt/03-pdf-engine`
- **Owned Files:** `c_src/pdfium_bridge.c`, `src/engine/pdf.rs`
- **Severity:** HIGH (Cold Start + Zoom Latency + RAM)

## Baseline Flamegraph Evidence
- `startup::cold_open_and_first_frame`: **114.33 ms** (integration test `cold_startup_first_frame_budget` failed at **54.38 ms**, budget `< 50 ms`).
- `pdf_engine::render_page_144dpi`: **5.638 ms/page** (16 MB peak transient RAM: 8 MB Rust + 8 MB PDFium).
- `pdf_engine::render_page_288dpi`: **68.893 ms/page** (64 MB peak transient RAM: 32 MB Rust + 32 MB PDFium).
- `pdf_engine::extract_digital_dense`: **1.073 ms/page** with thousands of per-character `font_name[64]` copies and heap `String` allocations.

## Root Causes
1. **Double-buffered render + redundant fill + scalar swizzle (`c_src/pdfium_bridge.c:86-127`, `src/engine/pdf.rs:172-194`):** Rust allocates & zeroes/255-fills an 8–72 MB buffer; C allocates a *second* `FPDFBitmap_Create`, fills white, renders, runs a scalar BGRx→RGBA copy loop, and destroys the bitmap. Using `FPDFBitmap_CreateEx(..., FPDFBitmap_BGRx, out_ptr, w*4)` with `FPDF_REVERSE_BYTE_ORDER` renders directly into Rust's buffer in RGBA order with zero 2nd allocation and zero copy (just fast `u32` alpha-byte fixup `px |= 0xFF000000`!).
2. **No `FPDF_PAGE` caching (`c_src/pdfium_bridge.c:96,125,383,465`):** Every `cov_pdfium_render_tile` and `cov_pdfium_extract_digital` calls `FPDF_LoadPage` and `FPDF_ClosePage`, re-parsing the PDF page stream 2–3× during cold open and every zoom step. Keeping a 4-slot `FPDF_PAGE` LRU per `CovPdfDoc` on `PDFIUM_WORKER` eliminates redundant parses.
3. **Per-character `font_name[64]` FFI & Rust `String` allocs (`c_src/pdfium_bridge.c:29-37,421-443`, `src/engine/pdf.rs:483-499`):** Interning font names into a per-page string table (`uint16_t font_id`) eliminates ~99.9% of allocations and shrinks `CovPdfCharObj` 3×. Also skip segment decomposition on opaque non-light filled paths with `n_seg > 16`.
4. **Unprioritized FIFO worker & `TileCache` bloat (`src/engine/pdf.rs:125-194, 621-708`):** Split high-priority interactive renders from background OCR/prefetch; coarsen `TileCache` DPI buckets (`96, 144, 216, 312, 384`), evict superseded DPI entries for the same page, and avoid `O(N)` `VecDeque::retain` on every cache hit. Add a batched `page_sizes()` method so callers don't do N synchronous IPC round-trips.

## Optimization Targets
- **2x–3x faster** `render_page_144dpi` / `render_page_288dpi` and **-50% peak render RAM**.
- Cold open + first frame solidly **< 35 ms** (well under the 50 ms budget).
- **2x–4x faster** `extract_digital_dense` with **~99% fewer** font string allocations and **3x–5x lower** `TileCache` RAM footprint.
