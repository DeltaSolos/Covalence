# 04 — O(N⁴) Table Detection, Unnecessary Prose CV, Slow Leptonica Morphology & 48× Tesseract Re-Init

- **Branch:** `opt/04-ocr-and-ink`
- **Owned Files:** `src/engine/ocr.rs`, `c_src/ocr_bridge.c`, `src/engine/ink_convert.rs`
- **Severity:** CRITICAL (10x–10,000x CPU + RAM)

## Baseline Flamegraph Evidence
- `ocr_detect::scan_cv_morphology_150dpi`: **2,601.287 ms (2.60 SECONDS/page!!)**, **1,748 KiB**, **12,135 allocs**
- `ink_convert::handwriting_to_text`: **1,184.968 ms** for just 4 strokes!
- `ink_convert::handwriting_to_math`: **523.549 ms** for just 4 strokes!
- `ocr_detect::scan_prose_page_with_raster`: **38.559 ms**, **10,351 allocs** on a plain digital prose page!
- `ocr_detect::scan_karopapier_grid_45x32`: **10.860 ms**, **1,722 KiB**, **14,242 allocs**!

## Root Causes
1. **`O(Y³·X·H)` table cell detection & `O(C²)` / `O(F·W)` / `O(F²)` scans (`src/engine/ocr.rs:914-1156, 1554-2435`):**
   - `detect_table_cells_from_lines` scans all `H`/`V` lines inside `O(Y²·X)` + `O(Y)` inner check (`O(N⁴)`!). Bucket `h_lines` by clustered `y` and `v_lines` by clustered `x`, and stop `j` at the *first* matching `h_line` -> `O(Y·X·log(H+V))`.
   - `assign_table_groups` runs `O(C²)` DFS; `filter_and_refine_candidates`, `is_toc_dot_leader`, `attach_labels_and_prompts` linearly scan all `W` words/lines despite being Y-sorted -> use `partition_point`!
   - `is_common_form_label` allocates up to 46 `format!(" {k}")` `String`s per call; `deduplicate_candidates` & `resolve_stacked_line_overlaps` are `O(F²)`.
2. **Digital prose pages unnecessarily trigger Leptonica CV (`src/engine/ocr.rs:208-221, 2482-2488`):**
   - When `d.chars.len() >= 8 && !d.has_large_image`, skip rasterization in `OcrWorker` AND skip Leptonica CV fallback in `HybridOcrBackend::scan_page` even when `d.paths.is_empty()` / `candidates.is_empty()`.
3. **Suboptimal Leptonica & Tesseract usage (`c_src/ocr_bridge.c:47-265`):**
   - `pixOpenBrick`/`pixCloseBrick` perform ~275 un-decomposed full-image bitblts -> use `pixOpenCompBrick`/`pixCloseCompBrick` (or `Dwa`).
   - Line-subtraction + `pixConvert1To8` run unconditionally even when `run_tesseract == 0`; when `run_tesseract == 1`, pass 1-bit `clean_bin` directly to `TessBaseAPISetImage2` instead of expanding 8× to 8-bit gray.
   - Replace pixel-by-pixel `pixGetPixel` in `bin_rect_density` with `pixCountPixelsInRect` / word popcount; pack 4 bytes/word in RGBA→Gray.
4. **Up to 48× redundant `TessBaseAPIInit3` neural-net loads per ink conversion (`c_src/ocr_bridge.c:350-409`, `src/engine/ink_convert.rs:331-377, 552-598`):**
   - Add a short-lived `CovOcrCropSession` (`new` / `recognize_gray` / `destroy`) reused ONLY for the duration of one `convert_strokes_to_field` call (maintaining `< 80 MB` idle RSS!), rasterize directly to 1-channel 8-bit gray (4× less RAM), and remove the duplicate `detect_fraction_bar` call in `parse_math_lines`.

## Optimization Targets
- **10x–100x** faster `scan_karopapier_grid_45x32` (`10.86 ms` -> `< 1.5 ms`).
- **30x–50x** faster `scan_prose_page_with_raster` (`38.56 ms` -> `< 1.0 ms`).
- **3x–10x** faster `scan_cv_morphology_150dpi` & **5x–15x** faster `handwriting_to_text` / `handwriting_to_math`.
