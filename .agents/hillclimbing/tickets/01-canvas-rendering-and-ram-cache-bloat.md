# 01 — Canvas Rendering, DotGrid/Pen Path Churn, O(P²) Viewport & Pixel Cache RAM Bloat

- **Branch:** `opt/01-canvas-rendering`
- **Owned Files:** `src/render/canvas.rs`
- **Severity:** CRITICAL (CPU + RAM)

## Baseline Flamegraph Evidence
- `canvas::full_frame_dense_dotgrid_light`: **100.466 ms/frame**, **157,306 KiB (157 MB)** heap alloc/frame, **238,357 allocs/frame**
- `canvas::full_frame_dark_invert`: **69.858 ms/frame**, **127,780 KiB (128 MB)** heap alloc/frame, **178,512 allocs/frame**
- `canvas::zoomed_3x_tiled_pan_1080p`: **16.834 ms/frame (~59 FPS)**, **16,019 KiB**, **54,284 allocs/frame**
- `canvas::pan_fast_path_1080p`: **3.426 ms/frame (~292 FPS)**, **4,635 KiB**, **6,006 allocs/frame**
- `canvas::live_active_pen_stroke_1080p`: **3.258 ms/frame (~307 FPS)**, **4,490 KiB**, **6,211 allocs/frame**
- `canvas::viewport_visible_pages_201pp`: **0.055 ms/call** (`O(P²)` scaling on large PDFs)
- Static cache footprint: **250–350+ MB** per `TinySkiaCanvas` across 4 full-screen buffers + `page_tile_bgra_cache` (72 MiB) + `page_bgra_cache` (61 MB) + `scaled_tiles` (78 MB) + unbounded `decoded_placed_images`.

## Root Causes
1. **`draw_page_guides` (`src/render/canvas.rs:5835-5931`):** `DotGrid` calls `PathBuilder::from_circle` + `fill_path` individually for 3,500–7,875 dots per page, and `render_page_into_pixmap` does NOT clip guides/fields/placed images to `clip_page_rect` on 512×512 zoom tiles (60K–190K `fill_path` calls per zoomed page!). `Ruled`/`Graph` also issue one `draw_line` per line instead of 1–2 batched paths.
2. **`draw_pen_ribbon` (`src/render/canvas.rs:7619-7672`):** Builds & rasterizes `2N` separate `PathBuilder` + `fill_path` calls per stroke (`O(N²)` during live 200 Hz pen drawing!).
3. **`ViewportTransform` (`src/render/canvas.rs:791-905`):** `visible_pages`, `closest_page_to_center`, and `screen_to_page_hit` call `page_y_offset_pt(doc, i)` inside `0..doc.pages.len()`, summing `0..i` every time (`O(P²)`).
4. **Per-frame UI hit-rect allocations (`src/render/canvas.rs:3510-3575, 5078-5615`):** `draw_dynamic_overlays` allocates `palette_hit_rects_full` & `right_bar_hit_rects` even when `use_docked_chrome == true`, and rebuilds `left_rail_hit_rects` & `right_inspector_hit_rects` (~150+ rects) on every hover/pan/zoom frame. `blit_bgra_buf_scaled_clipped` allocates a fresh `x_lut` `Vec` on every zoom frame.
5. **Scalar pixel loops (`src/render/canvas.rs:4007-4102, 4724-4730, 4858-5023`):** `invert_pixmap_for_dark_theme` and zoomed dark/rotated `blit_pdf_tile_clipped_scaled` use scalar `f32` per-pixel divisions; `blit_bgra_buf_premul_over` / `blit_rgba_pixmap_premul_over_bgra_buf` use scalar `/ 255` divisions; `rgba_to_bgra_slice` uses byte chunks instead of `u32` words; HSV color picker computes `hsv_to_rgb_canvas` per pixel.
6. **Cache RAM bloat & stale-entry bug (`src/render/canvas.rs:3299-3490, 2289-2347`):** Pushing updated page/tile entries without replacing existing entries for the same `page_index`/`(page_index, tx, ty)` fills caches with stale copies; `compute_right_bar_strip_key` hashes `doc.revision` unnecessarily; `compute_chrome_key` hashes closed modal strings every frame.
7. **Text layout churn (`src/render/canvas.rs:1707-1725, 7154-7182`):** `fit_wrapped_field_text` linearly steps down by `0.5 * scale_px` calling `wrap_lines` up to 30×; `nearest_char_index_in_line` is `O(L²)` with per-char `String` push + full `measure_text_width`.

## Optimization Targets
- **10x–50x** faster `full_frame_dense_dotgrid_light` & `zoomed_3x_tiled_pan_1080p` (target `< 10 ms` full build, `< 1.5 ms` 3x tiled pan, **>95% fewer allocations**).
- **3x–10x** faster `full_frame_dark_invert`, `pan_fast_path_1080p`, `live_active_pen_stroke_1080p`, and `viewport_visible_pages_201pp`.
- **60%+ lower** cache RAM footprint with in-place stale-entry replacement and reusable scratch buffers.
