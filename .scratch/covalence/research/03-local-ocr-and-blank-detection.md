# Ticket 03 Research Report: Fillable Field Detection & Local OCR Pipeline for Covalence

## Recommendation (TL;DR)

Use a **hybrid, deterministic-first cascade** with **zero Python runtime**:

1. **Digital PDF fast path:** Extract existing text runs, AcroForm widgets, and vector path geometry (`FPDF_PAGEOBJ_PATH` / `FPDFPath_*`) directly from the PDF engine — exact coordinates, sub-millisecond per page, zero ML.
2. **Scanned / image-only fallback (geometry):** Deterministic **Leptonica** (or native Rust/C++ raster) CV for solid underlines, dotted lines, empty boxes/table cells, and checkboxes — ~5–20 ms/page, zero model bytes.
3. **Scanned / image-only fallback (OCR):**
   - **Default (smallest, cleanest NixOS packaging, zero ORT bloat):** `libtesseract` + Leptonica with `tessdata_fast/eng.traineddata` (**~4.0 MB** model, ~2–5 MB `libtesseract.so`, native nixpkgs packages).
   - **Higher-accuracy optional/upgrade tier:** **`robertknight/ocrs`** (pure Rust via RTen, ~12–15 MB models, no C++ ML runtime) for clean Latin printed worksheets, OR **PaddleOCR PP-OCRv4/v5 Mobile** via `ort` (~20–25 MB models + ~30–50 MB `libonnxruntime.so`) only if handwriting/skewed/multilingual accuracy is required.
4. **Optional ML form-field fallback:** Keep **CommonForms `FFDNet-S` (ONNX, ~38.4 MB)** strictly as an opt-in/plug-in tier for messy scanned forms where deterministic CV misses faint/irregular boxes or checkboxes. Do **not** bundle it by default.

## 1. Local OCR Engines (Zero Python Runtime)

| Engine | Runtime / Lang | Model Size (on disk) | Engine Lib Size | Typical CPU Latency / Page | Accuracy & Script Notes | NixOS Packaging |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Tesseract (`tessdata_fast`)** | C++ (`libtesseract`) + Leptonica | `eng.traineddata`: **~4.0 MB** | `libtesseract.so`: **~2–5 MB** | ~50–250 ms/block (warm `TessBaseAPI`) | Good on clean printed text; weaker on cursive/messy scans & dotted-line artifacts unless lines are stripped first | First-class in nixpkgs |
| **Tesseract (`tessdata_best`)** | C++ (`libtesseract`) + Leptonica | `eng.traineddata`: **~14.7 MB** | Same (~2–5 MB) | Slower than `fast` | Better on degraded scans; still struggles on handwriting | Same |
| **`robertknight/ocrs`** | Pure Rust via **RTen** | **~12–15 MB total** | Rust crate, sub-MB overhead | Tens to low hundreds of ms (release) | Competitive on printed Latin; no cursive handwriting | Clean `buildRustPackage` (pre-fetch `.rten`) |
| **PaddleOCR / RapidOCR (PP-OCRv4/v5 Mobile)** | Rust (`ort`) or C++ ONNX Runtime | **~20–25 MB total** | `libonnxruntime.so`: **~30–50 MB** | ~50–100 ms/crop | Strongest overall accuracy incl. skew & PP-OCRv5 handwriting | Harder (`ORT_STRATEGY=system`, avoid `cdn.pyke.io`) |
| **EasyOCR** | **Disqualified** | N/A | N/A | N/A | PyTorch/Python-only | N/A |

## 2. Blank-Field Geometry Detection: Deterministic CV vs. Lightweight ML

| Approach | Footprint | CPU Latency | What It Handles Best | Weaknesses |
| :--- | :--- | :--- | :--- | :--- |
| **Deterministic CV (Leptonica)** | **0 MB** extra | **~5–20 ms/page** | Solid underlines, table grid cells, empty boxes, clean checkboxes | Needs tuned thresholds for faint/skewed scans or hand-drawn lines |
| **`PP-DocLayout-S` (PicoDet-S ONNX)** | **~4.7–4.8 MB** (+ ORT) | **~10–14.5 ms** | High-level regions (tables, paragraphs, headers) | Doesn't emit individual fillable blanks/checkboxes |
| **`PP-DocLayout-M` (PicoDet-L ONNX)** | **~22.6 MB** (+ ORT) | **~44.1 ms** | Better multi-column/table layout | Same: coarse layout |
| **CommonForms `FFDNet-S` (ONNX)** | **~38.4 MB** (+ ORT) | **~120 ms** median | Directly predicts TextBoxes, ChoiceButtons, Signatures | Pulls in ORT (~30–50 MB) + ~38 MB model |

### Deterministic CV Primitives (Leptonica)
1. **Solid underlines & table rules:** `pixOpenBrick` horizontal/vertical (with kernel larger than checkbox size).
2. **Line reconstruction & subtraction before OCR:** `pixSeedfillBinary()` and subtract line mask on scratch copy so underlines don't corrupt OCR.
3. **Dotted lines:** Short collinear connected components (`pixConnCompBB`) or 1D horizontal projection periodicity checks across ≥4–5 dots/dashes.
4. **Empty boxes & table cells:** Closed rectangular contours with near-0% interior foreground ink density.
5. **Checkboxes:** Near-square connected components (aspect ~0.85–1.15, ~8–20 pt) excluded from line-subtraction masks.

## 3. Digital vs. Scanned PDF Fast Path
1. Existing AcroForm fields first (exact rects, names, types).
2. Digital text + vector paths (e.g., `FPDF_PAGEOBJ_PATH`, `FPDFPath_*`, plus text runs of `_`, `.`, `…`, `☐`, `□`, `○`, `[ ]`).
3. Scanned/hybrid fallback: rasterize 150–200 DPI grayscale and run CV + OCR only when sparse/no digital text or full-page image.

## 4. Mapping Blanks to Context (Vim Nav & MCP)
- Reading-order sort (Y-overlap + multi-column gutter detection).
- Directional label association: checkboxes prefer text right; underlines/dotted lines prefer text left (fallback above); boxes/table cells prefer column header + row label.
- Attach nearest preceding numbered prompt/section header + neighboring fields for concise MCP context.

## Sources
- Tesseract `tessdata_fast` / `tessdata_best`: https://github.com/tesseract-ocr/tessdata_fast, https://github.com/tesseract-ocr/tessdata_best
- `robertknight/ocrs` & `ocrs-models`: https://github.com/robertknight/ocrs, https://huggingface.co/robertknight/ocrs-models
- PaddleOCR / PP-OCRv4 & PP-OCRv5: https://www.paddleocr.ai/
- CommonForms `FFDNet-S-cpu`: https://huggingface.co/jbarrow/FFDNet-S-cpu
- Leptonica docs: https://www.leptonica.org/
- PDFium `fpdf_edit.h`: https://pdfium.googlesource.com/
