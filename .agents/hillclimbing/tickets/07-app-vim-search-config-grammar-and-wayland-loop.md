# 07 — App Search/Config/FS Churn, Grammar Dict Leak & Wayland Idle-Hover/Scroll/Save Stalls

- **Branch:** `opt/07-app-wayland-grammar`
- **Owned Files:** `src/app/vim.rs`, `src/app/config.rs`, `src/wayland/window.rs`, `src/engine/grammar.rs`, `src/main.rs`
- **Severity:** CRITICAL (10x–100x Live Search, Idle CPU, Grammar RAM & UI Stalls)

## Baseline Flamegraph Evidence
- `app_vim::live_search_201_pages`: **1.031 ms**, **462 KiB**, **28,496 allocs PER KEYSTROKE**!
- `app_vim::config_save_and_load_toml`: **1.215 ms**, **1,185 KiB**, **11,846 allocs** per save+load (1,750-line TOML due to 240 padded white slots)!
- `grammar::check_text_paragraph_en`: **0.015 ms**, **359 allocs** for 46 words + permanent `Box::leak` of 4–25 MB Hunspell `HashSet<String>` per language!
- `window.rs`: Idle mouse hover redraws at 125–1000 Hz, smooth scroll allocates full 200-item `right_inspector_hit_rects` every tick, OCR scan runs blocking `save_sidecar` (`O(P²)`) on every scanned page, IPC saves sidecar on read-only MCP tools, startup double-hashes `orig_backup`!

## Root Causes
1. **Live Find/Search (`src/app/vim.rs:6332-6394`):** Allocates `w.text.to_ascii_lowercase()` for every `OcrWord` on every page + unbounded `Vec<&str>`/snippet `String`s per match. Use zero-alloc ASCII case-insensitive search + lazy/bounded snippet formatting (**10x–50x faster**, **>95% fewer allocs**!).
2. **Command autocomplete filesystem thrash & drag-select re-sort (`src/app/vim.rs:1503-1554, 5371-5423, 6772-6914, 7220-7277`):** Cache `list_sibling_pdfs` by `(dir, mtime)`; stop returning `AppCommand::Redraw` on `!left_down` mouse hover over PDF when no hover highlight/tooltip changed; cache line-grouped OCR words in `compute_text_selection`; use `char_indices` + `String::insert`/`remove` instead of `Vec<char>` rebuilds in `insert_char_in_field`/`Backspace`/`Delete`.
3. **288-slot padded `config.toml` (`src/app/config.rs:248-315, 460-537`):** Strip trailing default white padding when saving TOML (re-padding on load in `normalize()` without allocating default `Vec`s when `len >= 144`) (**5x–10x faster** save/load!).
4. **Grammar engine RAM leak & per-word allocs (`src/engine/grammar.rs:119-367, 547-587`):** Replace leaked `HashSet<String>` (`Box::leak`, 200k allocs) with a single flat byte blob + sorted `u32` offsets inside a bounded cache (no `Box::leak`, **5x–8x less RAM**); slice `&str` directly with one reused lowercase scratch buffer; eliminate `O(W²)` `issues.iter().any(...)` (**5x–15x faster**, **>90% fewer allocs**!).
5. **Wayland UI stalls & RAM leaks (`src/wayland/window.rs`, `src/main.rs`):**
   - Coalesce `PointerHandler::pointer_frame` events before calling `request_redraw`.
   - Pre-check Right Inspector bounding rect before calling `right_inspector_hit_rects` on `Axis` scroll & cache drag rect on slider/picker drag.
   - Batch/debounce `save_sidecar` in `drain_ocr_events` (save on `AllComplete` or periodically instead of every single page) and gate IPC `save_sidecar`/`request_redraw` on `doc.revision` changing!
   - Reuse `orig_sha` in `open_document` (skipping redundant full-file hash of `orig_backup`).
   - Use `render_tile` + `Pixmap::from_vec` in `capture_snip_png` instead of full-page 216 DPI render.
   - Clear & `shrink_to_fit()` `split_left_buf`/`split_right_buf` on `CloseSplit`; only clone requested pages in `:ask`.
   - Fix `need_raster` in `src/main.rs:116` so digital prose pages (`chars.len() >= 8 && !has_large_image`) don't trigger 150 DPI rasterization.

## Optimization Targets
- **10x–50x** faster `live_search_201_pages` (**>95% fewer allocs**).
- **5x–10x** faster `config_save_and_load_toml` & **5x–15x** faster `check_text_paragraph_en` (**>90% fewer allocs**, zero leaked dicts).
- Near-zero idle hover CPU, zero OCR/IPC UI stalls, zero split-pane close RAM leaks.
