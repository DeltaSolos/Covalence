# Ticket 01 Research Report: Native PDF Library Selection for Covalence

## Recommendation

Use **`PDFium` (BSD-3-Clause, minimal build with V8 and XFA disabled)** behind a thin single-threaded Rust/FFI worker seam (or `pdfium-render`), optionally paired with **`lopdf` (MIT)** for low-level PDF structure manipulation (e.g., Sidecar Overlay / Original Backup embedding or surgical `MediaBox`/incremental-update tasks).

## Comparison Matrix

| Library | Lang / FFI | License | Tile / Region Rasterization | Writing / Flattening (Paths, Text, Invisible OCR) | Page Geometry (`MediaBox` / `CropBox`) | Incremental vs Full Save | Typical Size & Deps | NixOS (`nixpkgs`) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **PDFium** | C++ / C ABI (`public/*.h`); Rust: `pdfium-render` | **BSD-3-Clause** | **Excellent.** `FPDF_RenderPageBitmapWithMatrix`. **Caveat:** globally single-threaded. | **Yes.** `FPDFPageObj_CreateNewPath`, `FPDFPageObj_CreateTextObj`, `FPDF_TEXTRENDERMODE_INVISIBLE`, `FPDFPage_GenerateContent`. | **Yes.** `FPDFPage_SetMediaBox`, `FPDFPage_SetCropBox`. | **Both.** `FPDF_INCREMENTAL` / `FPDF_NO_INCREMENTAL`. | Stripped `libpdfium.so`: **~6–8 MB** (minimal w/o V8/XFA). | `pkgs.pdfium` (source build via GN/Ninja). |
| **MuPDF** | C (`fitz.h`, `pdf.h`); Rust: `mupdf` | **AGPL v3 / Commercial** | **Excellent.** Per-thread `fz_context`. | **Yes.** Full PDF editing/creation. | **Yes.** `pdf_set_page_mediabox()`. | **Both.** `do_incremental`. | `libmupdf.so`: **~15–30+ MB** (embedded Noto fonts). | `pkgs.mupdf` (fast, cached). |
| **Poppler** | C++ / `poppler-glib` (GObject + Cairo) | **GPL v2+** | **Good.** Via Cairo. | **Poor.** No general vector/OCR authoring API. | Limited. | Annotation/form only. | Heavier closure (GLib/Cairo/Fontconfig). | `pkgs.poppler`. |
| **`lopdf`** | Pure Rust | **MIT** | **None.** | **Low-level.** Direct object/content-stream editing. | **Yes.** Direct `/MediaBox`/`/CropBox` edits. | **Both.** `IncrementalDocument`. | Tiny pure-Rust crate. | Built via Cargo. |
| **`hayro`** | Pure Rust | **Apache-2.0 / MIT** | CPU-only rasterizer (correctness > speed). | **None.** Read-only. | N/A. | N/A. | Tiny pure-Rust. | Built via Cargo. |
| **`pdf-writer` / `krilla`** | Pure Rust | **Apache-2.0 / MIT** | **None.** | Create-from-scratch only. | New pages only. | Full output only. | Tiny pure-Rust. | Built via Cargo. |
| **`pdf-rs` (`pdf`)** | Pure Rust | **MIT** | None. | Experimental. | Experimental. | Experimental. | Pure Rust. | Built via Cargo. |

## Key Notes
- **AGPL flag on MuPDF:** Only viable if Covalence commits to AGPLv3 end-to-end (including MCP server interaction) or purchases a commercial license.
- **PDFium thread-safety:** Globally non-thread-safe. Serialize all `FPDF_*` calls on one dedicated background worker thread (keeps UI smooth).
- **Minimal closure:** PDFium without V8/XFA avoids GLib/Cairo/GTK and stays ~6–8 MB stripped.
- **Pure-Rust gap:** No pure-Rust crate covers both fast mature rendering and full read-modify-write editing yet. A clean trait seam lets Covalence revisit `hayro` + `lopdf` later.

## Primary Sources
- PDFium: https://github.com/chromium/pdfium/blob/main/LICENSE, https://pdfium.googlesource.com/pdfium/+/main/public/fpdf_edit.h, https://pdfium.googlesource.com/pdfium/+/main/public/fpdf_transformpage.h, https://pdfium.googlesource.com/pdfium/+/main/public/fpdf_save.h, https://github.com/ajrcarey/pdfium-render
- MuPDF: https://mupdf.com/, https://artifex.com/licensing/, https://mupdf.readthedocs.io/en/latest/
- Poppler: https://poppler.freedesktop.org/
- Pure Rust: https://github.com/LaurenzV/hayro, https://github.com/J-F-Liu/lopdf, https://github.com/typst/pdf-writer, https://github.com/LaurenzV/krilla
