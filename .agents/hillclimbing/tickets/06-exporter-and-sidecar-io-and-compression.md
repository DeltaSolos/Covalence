# 06 — PDF Export RAM/Size/Speed Bloat, Sidecar Per-Byte I/O & Full-File SHA-256 Read

- **Branch:** `opt/06-storage-export-sidecar`
- **Owned Files:** `src/storage/exporter.rs`, `src/storage/sidecar.rs`, `src/storage/paths.rs`
- **Severity:** CRITICAL (5x–20x Export Speed/Size + Sidecar I/O + Startup RAM)

## Baseline Flamegraph Evidence
- `exporter::export_pdf_wysiwyg_light`: **176.723 ms**, **87,992 KiB (88 MB)** heap alloc, **183,350 allocs**, **617.8 KiB** PDF size!
- `exporter::export_pdf_wysiwyg_dark_invert`: **240.325 ms**, **47,126 KiB (47 MB)** heap alloc, **690.4 KiB** PDF size!
- `sidecar::save_sidecar_v5_zstd`: **2.206 ms**, **1,288 KiB**; `sidecar::load_sidecar_v5_zstd`: **0.827 ms**, **1,671 KiB**, **2,346 allocs**.
- `paths::sha256_file`: `fs::read(path)` allocates a `Vec<u8>` equal to the entire PDF size (50+ MB RAM spike on large PDFs).

## Root Causes
1. **Uncompressed PDF streams, per-segment strokes & redundant guide ops (`src/storage/exporter.rs:341,443,681-766,1238-1286`):**
   - `write_pen_strokes` emits `{w} w {ax} {ay} m {bx} {by} l S\n` per segment even when width is constant -> coalesce consecutive segments of equal quantized width into one subpath (`m l ... l S`).
   - Hoist guide `RG`/`w` outside loops in `write_page_guide`, and Flate-compress content streams.
2. **18 MB wasted clone + uncropped 300 DPI field pixmaps + slow float divisions (`src/storage/exporter.rs:296,860-949,1011-1076`):**
   - `Pixmap::from_vec(img.rgba.clone(), ...)` needlessly clones an 18 MB 216 DPI RGBA buffer -> move `img.rgba` (zero-copy!).
   - `add_transparent_pixmap_xobject` encodes full uncropped 300 DPI field rects (up to 46 MB peak per field!) with 3 float divisions per pixel -> crop to tight non-zero alpha bounding box (adjusting placement transform) + 256-entry unpremultiply LUT + `a == 255` fast path!
   - `add_rgb_pixmap_xobject` uses `/ 255` per pixel even when `a == 255` -> add opaque fast path.
3. **`O(L²)` overflow truncation + redundant disk SHA-256 + per-word `String` allocs (`src/storage/exporter.rs:199-205,843,1149-1168`):**
   - Fix `O(L²)` single-line overflow truncation to `O(L)` binary search / incremental char widths; write `escape_pdf_literal` into `&mut String` directly; hash output bytes during save (`BufWriter` + `Sha256` tee) instead of re-reading from disk.
4. **Sidecar per-byte trait I/O, tiny buffer, un-sized Zstd decode & temp allocs (`src/storage/sidecar.rs:44-96,314-792`):**
   - Pre-size `payload` buffer, replace per-byte `w.write_all(&[b])` with `Vec::push(b)`, replace `Cursor::read_exact(&mut [0u8; 1])` with direct `&[u8]` slice reader (zero-copy `&[u8]` slicing for JSON & UTF-8 strings!), use Zstd level `1`, avoid `body.to_vec()` when uncompressed, and use `zstd::bulk::decompress` / frame content size to avoid reallocs on load. Keep 100% Sidecar v5 format compatibility!
5. **Streaming `sha256_file` (`src/storage/paths.rs:52-55`):** Read in 64 KiB stack chunks instead of `fs::read(path)` (0 heap bytes vs 50+ MB!).

## Optimization Targets
- **3x–10x** faster `export_pdf_wysiwyg_light` & `export_pdf_wysiwyg_dark_invert`, **50%+ smaller** exported PDFs, **70%+ less** export heap RAM.
- **3x–8x** faster `save_sidecar_v5_zstd` & `load_sidecar_v5_zstd`, **50%+ fewer** allocations.
- **0-heap** streaming `sha256_file`.
