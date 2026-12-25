# 02 — Uncached Styled Glyph Rasterization, Eager 3-Font Cold Start & Exponential LaTeX Math Layout

- **Branch:** `opt/02-text-and-math`
- **Owned Files:** `src/render/text.rs`, `src/render/math.rs`, `src/render/theme.rs`
- **Severity:** CRITICAL (CPU + Startup + RAM)

## Baseline Flamegraph Evidence
- `text_math::draw_styled_chars_custom_font`: **3.927 ms**, **4,351.4 KiB (4.35 MB)** heap alloc, **10,535 allocs** for 180 chars (**100x slower** and **8,700x more heap bytes** than `draw_plain_text_rgba` at 0.039 ms / 0.5 KiB!).
- `text_math::draw_latex_field_rendered`: **0.105 ms**, **29.8 KiB**, **164 allocs** per call (re-parses AST and re-measures subtrees exponentially every rebuild).
- `startup::cold_open_and_first_frame`: **114.33 ms**, **83.3 MB**, **176,003 allocs** — eagerly parsing 3 TTF fonts (`DejaVuSans`, `DejaVuSerif`, `DejaVuSansMono`) on startup adds significant latency and allocation churn.

## Root Causes
1. **Uncached styled glyph rasterization (`src/render/text.rs:214-273, 603-767`):** `draw_styled_char_rgba` allocates `fam_name.to_string()`, locks `styled_fonts` `Mutex`, and calls `entry.font.rasterize(ch, size)` completely uncached on EVERY character! `measure_styled_char_width` and `styled_line_metrics` repeat the same `String` allocation + `Mutex::lock` per char.
2. **Eager 3-font load & cache thrashing (`src/render/text.rs:41-155, 311-395`):** `FontAtlas::new` eagerly reads and parses `DejaVuSerif` and `DejaVuSansMono` even when only `Sans` is needed for initial UI/render. The glyph `cache` calls `guard.clear()` at 4096 entries (flushing all hot glyphs). `styled_fonts` allows up to 128 duplicate parsed `Font`s without deduplicating by `(PathBuf, collection_index)`. `blit_coverage` / `blit_coverage_styled` use scalar `/ 255` divisions.
3. **Zero AST cache & `O(2^d)` measurement in LaTeX math (`src/render/math.rs:479-968`):** `draw_latex_field_rendered` re-parses the full LaTeX AST on every call, runs up to 16 full recursive `measure_math_node` auto-fit passes, and `draw_math_node` re-calls `measure_math_node` on children at every nesting level (`O(2^d)` blowup + double cell measurement in `Matrix`).
4. **Byte-inefficient CSS comment stripping (`src/render/theme.rs:328-347`):** Copies GTK CSS char-by-char via `input[i..].chars().next()`.

## Optimization Targets
- **30x–100x** faster `draw_styled_chars_custom_font` (target `< 0.08 ms`, `< 10 KiB` alloc after warm cache!).
- **5x–20x** faster `draw_latex_field_rendered` with cached parsed AST + single-pass measured layout tree + binary-search font fitting.
- Lazy-load `Serif` & `Mono` in `FontAtlas::new` to cut cold-start time & startup RAM/allocations, deduplicate `Arc<Font>` by `(PathBuf, index)`, and replace `clear()` with half-eviction.
