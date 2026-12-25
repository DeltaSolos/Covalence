# Covalence Performance & RAM Profile (baseline)

| System | Benchmark | Iters | Total (ms) | Per-Iter (ms) | Heap Alloc / Iter (KiB) | Allocs / Iter | Notes |
|---|---|---:|---:|---:|---:|---:|---|
| `startup` | `cold_open_and_first_frame` | 1 | 114.33 | 114.332 | 83324.0 | 176003 | 800x600 |
| `pdf_engine` | `render_page_144dpi` | 8 | 45.10 | 5.638 | 0.6 | 2 | A4 144 DPI |
| `pdf_engine` | `render_page_288dpi` | 4 | 275.57 | 68.893 | 0.6 | 2 | A4 288 DPI |
| `pdf_engine` | `extract_digital_dense` | 10 | 10.73 | 1.073 | 0.6 | 2 | karopapier page |
| `ocr_detect` | `scan_karopapier_grid_45x32` | 3 | 32.58 | 10.860 | 1722.2 | 14242 | 45x32 grid + 250 words |
| `ocr_detect` | `scan_prose_page_with_raster` | 3 | 115.68 | 38.559 | 387.1 | 10351 | digital prose w/ 0 paths |
| `ocr_detect` | `scan_cv_morphology_150dpi` | 2 | 5202.57 | 2601.287 | 1747.9 | 12135 | Leptonica CV + OCR |
| `ink_convert` | `handwriting_to_math` | 1 | 523.55 | 523.549 | 303.7 | 138 | 2 + 3 strokes |
| `ink_convert` | `handwriting_to_text` | 1 | 1184.97 | 1184.968 | 443.7 | 226 | 2 + 3 strokes |
| `text_math` | `wrap_and_fit_font_size` | 40 | 0.69 | 0.017 | 2.4 | 13 | 180 chars |
| `text_math` | `draw_styled_chars_custom_font` | 15 | 58.90 | 3.927 | 4351.4 | 10535 | 180 styled chars (bold+italic) |
| `text_math` | `draw_plain_text_rgba` | 30 | 1.16 | 0.039 | 0.5 | 3 | 180 chars |
| `text_math` | `draw_latex_field_rendered` | 30 | 3.16 | 0.105 | 29.8 | 164 | nested frac+sqrt+matrix |
| `canvas` | `full_frame_dense_dotgrid_light` | 6 | 602.79 | 100.466 | 157306.4 | 238357 | 1080p, 180 strokes, DotGrid, 201pp |
| `canvas` | `full_frame_dark_invert` | 6 | 419.15 | 69.858 | 127779.6 | 178512 | 1080p Invert-Paper |
| `canvas` | `pan_fast_path_1080p` | 30 | 102.78 | 3.426 | 4634.7 | 6006 | 1080p 201pp circular pan |
| `canvas` | `zoomed_3x_tiled_pan_1080p` | 12 | 202.01 | 16.834 | 16019.4 | 54284 | 1080p 3.0x tiled pan |
| `canvas` | `live_zoom_fast_path_1080p` | 24 | 37.94 | 1.581 | 584.3 | 18 | 1080p 1.0x..3.2x |
| `canvas` | `live_active_pen_stroke_1080p` | 40 | 130.32 | 3.258 | 4490.2 | 6211 | growing 40..240pt stroke |
| `canvas` | `viewport_visible_pages_201pp` | 200 | 10.99 | 0.055 | 0.0 | 1 | 201-page doc |
| `model` | `erase_at_live_600_strokes` | 60 | 11.49 | 0.191 | 1466.5 | 829 | 600 strokes x 120 pts |
| `model` | `recognize_or_smooth_240pts` | 100 | 0.24 | 0.002 | 11.3 | 7 | 240-pt stroke |
| `model` | `field_style_at_char_loop` | 100 | 1.71 | 0.017 | 5.6 | 440 | 200 chars x style_at_char |
| `model` | `undo_push_550_actions` | 1 | 0.16 | 0.163 | 270.9 | 8 | overflows 512 ring |
| `app_vim` | `right_inspector_and_rail_hit_rects` | 200 | 0.14 | 0.001 | 11.2 | 4 | 144 colors + 201pp |
| `app_vim` | `live_search_201_pages` | 30 | 30.92 | 1.031 | 462.4 | 28496 | 24,400 OCR words |
| `app_vim` | `config_save_and_load_toml` | 20 | 24.29 | 1.215 | 1184.7 | 11846 | 288-slot color arrays |
| `grammar` | `check_text_paragraph_en` | 50 | 0.76 | 0.015 | 9.9 | 359 | 46 words EN |
| `sidecar` | `save_sidecar_v5_zstd` | 5 | 11.03 | 2.206 | 1287.8 | 64 | 11pp + 180 strokes + PNG snip |
| `sidecar` | `load_sidecar_v5_zstd` | 5 | 4.14 | 0.827 | 1671.2 | 2346 | 11pp + 180 strokes + PNG snip |
| `exporter` | `export_pdf_wysiwyg_light` | 2 | 353.45 | 176.723 | 87991.8 | 183350 | 3pp + strokes + LaTeX + rich + snip |
| `exporter` | `export_pdf_wysiwyg_dark_invert` | 1 | 240.33 | 240.325 | 47125.8 | 3859 | 3pp 216 DPI dark invert |
| `mcp` | `tool_get_document_overview_41pp` | 15 | 5.66 | 0.377 | 256.1 | 3978 | 41 pages |
| `mcp` | `tool_search_document_41pp` | 15 | 3.78 | 0.252 | 260.3 | 3542 | 41 pages |
| `mcp` | `tool_get_page_image_png` | 4 | 21.49 | 5.374 | 6497.9 | 49 | 144 DPI PNG + base64 |

## Artifact Sizes
- Exported Light PDF: **617.8 KiB**
- Exported Dark-Invert PDF: **690.4 KiB**
- Sidecar v5 (Zstd): **12.2 KiB**
- `size_of::<UndoAction>()`: **272 bytes**
- `size_of::<Stroke>()`: **56 bytes**
- `size_of::<FillableField>()`: **240 bytes**
