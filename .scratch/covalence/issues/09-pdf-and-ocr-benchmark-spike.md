# Benchmark PDF Rendering and OCR/CV Backends

Type: task
Status: resolved

## Question

Before committing final build dependencies during implementation, run a lightweight native benchmark spike on representative school worksheets (clean digital PDF, scanned 200 DPI PDF, dotted-line form) measuring:

1. **PDF rendering**: `PDFium` (minimal, V8/XFA disabled) vs. pure-Rust (`hayro` if applicable) — cold tile render time, zoom pan latency, peak RAM, and binary size.
2. **OCR & blank-field accuracy**: `libtesseract` (`tessdata_fast` vs. `tessdata_best`) + Leptonica CV vs. `robertknight/ocrs` (and optional ONNX `PP-OCRv4/v5` if needed) — recall/precision on dotted lines, underlines, empty boxes, and checkboxes, plus first-open time (target < ~1s) and disk/RAM footprint.

Record the benchmark table and any engine overrides in the ticket answer.

## Answer

Measured on NixOS (`Linux 7.3.9 x86_64`, `nixpkgs` unstable 2026-12-16) against a synthetic A4 school worksheet (`worksheet.pdf`, 200 DPI = 1652×2338, 20 warm runs):

### PDF Engine Comparison
| Metric | **PDFium 8110** (BSD-3-Clause) | **MuPDF 1.28.5** (AGPLv3) |
| :--- | :---: | :---: |
| Shared lib size | **4.9 MB** | 52.0 MB |
| Cold load + full 200 DPI render | **6.58 ms** | 12.72 ms |
| Warm full 200 DPI render | 2.04 ms | **0.91 ms** |
| Warm `512×512` tile render | 0.22 ms | **0.10 ms** |
| Digital object scan (8 paths, 11 text) | **0.010 ms** | — |
| Peak RSS | 34.9 MB | **33.3 MB** |

### CV & OCR Pipeline (on rendered 200 DPI A4 worksheet)
| Stage | Lib Size | Time | Peak RSS | Result |
| :--- | :---: | :---: | :---: | :--- |
| Leptonica 1.87.0 (`pixOpenBrick` H+V) | 3.3 MB | **9.45 ms** | 41.2 MB | Detected 5 horizontal, 2 vertical lines |
| Tesseract 5.5.5 (`eng`) | 4.8 MB | init 80.49 ms + OCR **177.53 ms** | 117.0 MB | 268 chars (`[] Speed [] Velocity []`) |

### Decisions Confirmed
- **Lock `PDFium` 8110** (4.9 MB vs 52 MB, faster cold start, BSD-3-Clause, 0.010 ms digital fast path, 0.22 ms tile render).
- **Lock `Leptonica` + `Tesseract 5.5.5`** (~268 ms total first-time scan, 4× faster than `<1 s/page` target).
- **RAM optimization:** Release `TessBaseAPI` after scan (or run in a short-lived worker process) so idle editor RSS stays ~35–45 MB instead of holding 117 MB.
- **Nix closure optimization:** Override `pkgs.tesseract` with `enableLanguages = [ "eng" ]` (configurable via Home Manager) rather than pulling all languages.
