# Covalence Performance & RAM Profile (after)

| System | Benchmark | Iters | Total (ms) | Per-Iter (ms) | Heap Alloc / Iter (KiB) | Allocs / Iter | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| `startup` | `cold_open_and_first_frame` | 1 | 85.19 | 85.186 | 70475.3 | 162941 | 800x600 |
| `pdf_engine` | `render_page_144dpi` | 8 | 85.82 | 10.728 | 0.6 | 2 | A4 144 DPI |
| `pdf_engine` | `render_page_288dpi` | 4 | 79.95 | 19.987 | 0.6 | 2 | A4 288 DPI |
| `pdf_engine` | `extract_digital_dense` | 10 | 8.45 | 0.845 | 0.6 | 2 | karopapier page |
| `ocr_detect` | `scan_karopapier_grid_45x32` | 3 | 2.04 | 0.679 | 465.1 | 2571 | 45x32 grid + 250 words |
| `ocr_detect` | `scan_prose_page_with_raster` | 3 | 1.92 | 0.639 | 194.5 | 5166 | digital prose w/ 0 paths |
| `ocr_detect` | `scan_cv_morphology_150dpi` | 2 | 4512.49 | 2256.243 | 563.0 | 907 | Leptonica CV + OCR |
| `ink_convert` | `handwriting_to_math` | 1 | 131.16 | 131.164 | 249.6 | 109 | 2 + 3 strokes |
| `ink_convert` | `handwriting_to_text` | 1 | 190.60 | 190.605 | 537.6 | 205 | 2 + 3 strokes |
| `text_math` | `wrap_and_fit_font_size` | 40 | 1.56 | 0.039 | 0.5 | 8 | 180 chars |
| `text_math` | `draw_styled_chars_custom_font` | 15 | 5.45 | 0.364 | 1.1 | 7 | 180 styled chars (bold+italic) |
| `text_math` | `draw_plain_text_rgba` | 30 | 1.94 | 0.065 | 0.0 | 0 | 180 chars |
| `text_math` | `draw_latex_field_rendered` | 30 | 3.27 | 0.109 | 1.3 | 7 | nested frac+sqrt+matrix |
| `canvas` | `full_frame_dense_dotgrid_light` | 6 | 270.66 | 45.111 | 22687.6 | 33632 | 1080p, 180 strokes, DotGrid, 201pp |
| `canvas` | `full_frame_dark_invert` | 6 | 120.26 | 20.043 | 6949.3 | 4366 | 1080p Invert-Paper |
| `canvas` | `pan_fast_path_1080p` | 30 | 58.43 | 1.948 | 678.2 | 191 | 1080p 201pp circular pan |
| `canvas` | `zoomed_3x_tiled_pan_1080p` | 12 | 42.17 | 3.514 | 2225.5 | 413 | 1080p 3.0x tiled pan |
| `canvas` | `live_zoom_fast_path_1080p` | 24 | 32.90 | 1.371 | 571.7 | 11 | 1080p 1.0x..3.2x |
| `canvas` | `live_active_pen_stroke_1080p` | 40 | 56.86 | 1.421 | 242.8 | 154 | growing 40..240pt stroke |
| `canvas` | `viewport_visible_pages_201pp` | 200 | 0.11 | 0.001 | 0.0 | 1 | 201-page doc |
| `model` | `erase_at_live_600_strokes` | 60 | 0.54 | 0.009 | 9.5 | 6 | 600 strokes x 120 pts |
| `model` | `recognize_or_smooth_240pts` | 100 | 0.18 | 0.002 | 1.1 | 2 | 240-pt stroke |
| `model` | `field_style_at_char_loop` | 100 | 0.42 | 0.004 | 2.6 | 200 | 200 chars x style_at_char |
| `model` | `undo_push_550_actions` | 1 | 0.03 | 0.028 | 270.9 | 8 | overflows 512 ring |
| `app_vim` | `right_inspector_and_rail_hit_rects` | 200 | 0.13 | 0.001 | 11.2 | 4 | 144 colors + 201pp |
| `app_vim` | `live_search_201_pages` | 30 | 7.02 | 0.234 | 11.3 | 32 | 24,400 OCR words |
| `app_vim` | `config_save_and_load_toml` | 20 | 9.19 | 0.459 | 75.1 | 478 | 288-slot color arrays |
| `grammar` | `check_text_paragraph_en` | 50 | 0.28 | 0.006 | 1.2 | 14 | 46 words EN |
| `sidecar` | `save_sidecar_v5_zstd` | 5 | 7.16 | 1.432 | 518.3 | 5 | 11pp + 180 strokes + PNG snip |
| `sidecar` | `load_sidecar_v5_zstd` | 5 | 2.92 | 0.584 | 778.6 | 2313 | 11pp + 180 strokes + PNG snip |
| `exporter` | `export_pdf_wysiwyg_light` | 2 | 267.04 | 133.521 | 12682.7 | 2176 | 3pp + strokes + LaTeX + rich + snip |
| `exporter` | `export_pdf_wysiwyg_dark_invert` | 1 | 184.98 | 184.981 | 12950.4 | 1951 | 3pp 216 DPI dark invert |
| `mcp` | `tool_get_document_overview_41pp` | 15 | 1.76 | 0.117 | 34.5 | 588 | 41 pages |
| `mcp` | `tool_search_document_41pp` | 15 | 1.24 | 0.082 | 15.4 | 136 | 41 pages |
| `mcp` | `tool_get_page_image_png` | 4 | 19.17 | 4.792 | 3498.2 | 42 | 144 DPI PNG + base64 |

## Artifact Sizes
- Exported Light PDF: **141.4 KiB**
- Exported Dark-Invert PDF: **208.8 KiB**
- Sidecar v5 (Zstd): **12.9 KiB**
- `size_of::<UndoAction>()`: **272 bytes**
- `size_of::<Stroke>()`: **56 bytes**
- `size_of::<FillableField>()`: **240 bytes**
