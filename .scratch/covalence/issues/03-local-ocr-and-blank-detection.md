# Local OCR and Blank-Field Detection Pipeline

Type: research
Status: resolved

## Question

What local, offline-capable C/C++/Rust OCR engines and computer-vision techniques give the best accuracy-to-performance ratio for detecting **Fillable Fields** in both scanned and digital PDFs (e.g., school worksheets and forms)?

Specifically evaluate:

1. **OCR engines**: **Tesseract** (C++ API / Leptonica), **PaddleOCR / RapidOCR via ONNX Runtime** (C++/Rust `ort`), or alternatives with zero Python runtime dependency.
2. **Blank-field geometry detection**: detecting dotted lines, solid underlines, empty boxes/table cells, and checkboxes using deterministic C++/Rust image processing (morphological ops, Hough/line projection, connected components, run-length encoding) vs. lightweight local ML layout models.
3. **Digital vs. scanned PDFs**: leveraging existing PDF text/vector paths directly when present, falling back to OCR + CV only for scanned/image pages.
4. **Performance & memory footprint**: cold-start time, per-page latency, model size on disk, and NixOS packaging.
5. **Context extraction**: mapping each detected blank to its surrounding text/label so Vim navigation and MCP agents understand what the field is asking for.

## Answer

Recommended **hybrid, deterministic-first cascade** with zero Python runtime: (1) digital PDF fast path (AcroForm + vector paths + text runs like `___`/`☐`), (2) Leptonica deterministic CV (~5–20 ms/page, 0 MB extra) for scanned lines/dots/boxes/checkboxes, (3) `libtesseract` + `tessdata_fast` (~4 MB model, first-class nixpkgs, lazy-loaded) as default OCR with `robertknight/ocrs` or optional `ort`/PP-OCRv4/v5 & CommonForms `FFDNet-S` as upgrade tiers.

Full findings: [03-local-ocr-and-blank-detection.md](../research/03-local-ocr-and-blank-detection.md).
