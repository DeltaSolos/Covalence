# 08 — MCP Tools Redundant OCR Line Rebuilds, Headless Full-Reloads & PNG Pipeline Copies

- **Branch:** `opt/08-mcp-tools`
- **Owned Files:** `src/mcp/tools.rs`, `src/mcp/server.rs`, `src/mcp/ipc.rs`
- **Severity:** HIGH (5x–100x MCP Tool Latency & RAM)

## Baseline Flamegraph Evidence
- `mcp::tool_get_document_overview_41pp`: **0.377 ms**, **256 KiB**, **3,978 allocs** (41 pages)
- `mcp::tool_search_document_41pp`: **0.252 ms**, **260 KiB**, **3,542 allocs** (41 pages)
- `mcp::tool_get_page_image_png`: **5.374 ms**, **6,498 KiB** (144 DPI PNG + base64)

## Root Causes
1. **`tool_get_document_overview` (`src/mcp/tools.rs:324-328`):** Calls `reconstruct_ocr_lines(&page.ocr_words)` (`O(W log W)` sort + allocating a `String` for EVERY line on EVERY page) just to take the first non-empty line as `first_heading`. A single-pass min-Y scan for top-line words is **20x–50x faster** with near-zero allocs.
2. **`tool_search_document` (`src/mcp/tools.rs:449-519, 1121`):** Calls `reconstruct_ocr_lines` + `.to_ascii_lowercase()` on EVERY page even after `matches.len() >= max_results`, and `snippet_around` lowercases matching lines a second time. Use zero-alloc ASCII case-insensitive matching and fast word-level scanning without full line rebuilds on non-matching pages!
3. **`tool_get_page_image` (`src/mcp/tools.rs:957-1067`):** Allocates a redundant second `Pixmap` (up to 16 MB) and memcpys `rendered.rgba` instead of zero-copy `Pixmap::from_vec`. `server.rs:124,285` serializes huge base64 JSON twice into intermediate `String`/`Vec<u8>`.
4. **Headless MCP reloads everything per call (`src/mcp/server.rs:194-257`):** `dispatch_headless` re-reads & SHA-256 hashes the entire PDF and decompresses the entire sidecar on EVERY JSON-RPC `tools/call`! Cache the loaded `Document` (invalidated by sidecar mtime/size) across stdio calls (**30x–100x faster** multi-call headless sessions), and include `get_page_image` in `need_pdf_engine`!
5. **Other `tools.rs` inefficiencies:**
   - `scan_single_page` (`tools.rs:935-945`): skips 144 DPI re-scan when `d.chars.len() >= 8 && !d.has_large_image`.
   - `tool_propose_fills` (`536-540`) & `tool_get_page_context` (`372`): replace `O(F * P)` linear scans with `HashMap` lookups.
   - `tool_propose_shapes` (`604-608`): only inspect shape IDs on targeted pages instead of cloning across the entire document.

## Optimization Targets
- **10x–40x** faster `tool_get_document_overview_41pp` & **5x–20x** faster `tool_search_document_41pp` (**>90% fewer allocs**).
- **2x–4x lower** heap RAM in `tool_get_page_image_png` (zero-copy `Pixmap::from_vec`).
- **30x–100x faster** repeated headless MCP calls via document caching.
