# Covalence Visual QA Check Registry

Living catalog of visual & interactive UI invariants verified on demand by the **Visual QA Agent Suite** (`.agents/skills/visual-qa/SKILL.md`).

Mark items as `[INTENDED]`, `[BUG]`, or `[NEEDS HUMAN REVIEW]` whenever the user reviews findings.

---

## Core Layout & Chrome Checks

- **`01_main_casual_ui.png`** `[INTENDED]`
  - Left Tool Rail, Right Inspector, Bottom Statusline, and PDF canvas have crisp `0px` sharp edges and zero mutual overlap.
  - All monochrome wireframe icons, section headers, color swatches, and statusline text are legible and unclipped.

## Floating Overlays & Collision Checks

- **`02_math_convert_quick_actions.png`** `[INTENDED]`
  - `[= Calculate]` and `[Revert Ink]` buttons sit cleanly above the math box with clear breathing room above the top-middle Move grip and top-right `x` delete handle.
  - The `"Original Handwriting (Math)"` preview card NEVER covers `[= Calculate]`, `[Revert Ink]`, or the text box handles (placed cleanly below/beside the box instead).
  - Using GTK `theme.accent` blue text on dark `theme.window_bg` for `[= Calculate]` and `"Original Handwriting (Math)"` headers is **explicitly intended** by the user (do not flag as low-contrast).
- **`05_text_selection_formatting_bar.png`** `[INTENDED]`
  - The 3-row formatting Quick Action Bar (`[Font v] [A-] [A+] [B][I][U][S]`, 10-swatch color row, `[Copy][Cut][Paste]`) clears the top Move/Delete handles and stays inside the canvas bounds without clipping under the Left Rail or Right Inspector.
- **`10_ink_selection_direct_calculate_bar.png`** `[INTENDED]`
  - Selecting handwritten strokes ending with `=` shows `[= Calculate] [To Text] [To Math] [+Stamp]` cleanly above the selection with zero overlap over the selected strokes.

## Handwritten Math & Direct Ink Calculation

- **`03_direct_ink_calculate_handwritten.png`** `[INTENDED]`
  - Original handwritten strokes (`2 + 3 =`) remain untouched on the page.
  - Calculated answer (`5`) renders in the bundled handwritten font (`Excalifont`) directly to the right of `=` in matching ink color and height.
  - When focused/hovered, the `"Detected Equation"` card renders cleanly clear of the answer and Quick Actions.
- **`04_handwritten_math_showcase.png`** `[INTENDED]`
  - Complex calculated answers (`x^2`, `\frac{1}{3}`, `\sqrt{x^2 + y^2}`, `\int_0^1`, `\sum_{k=1}^n`) render cleanly in handwritten style (`Excalifont` + round-capped math bars/radicals/delimiters) with readable superscripts, fractions, radicals, and Greek letters — visually distinct from the formal serif LaTeX reference line at the bottom.

## Post-Page Notes, GTK Theming & White-Paper Export Inversion

- **`06_after_last_page_gap_pill.png`** `[INTENDED]`
  - Hovering directly below the last page (even on a 1-page PDF) reveals the `+ Click to type note page` pill cleanly centered below the page with no clipping into the statusline.
- **`07_dynamic_note_gtk_dark.png`** `[INTENDED]`
  - Dynamic note pages between or after pages match the dark GTK canvas background (NO stark white paper rectangle expanding!) with crisp light GTK foreground text, 3px left accent bar, `MD` tag, and clearly visible white/light-gray/colored ink strokes.
- **`08_dynamic_note_export_white_inverted.png`** `[INTENDED]`
  - Exported PDF of the dynamic note page defaults to clean **white paper** + **black text**.
  - White and light-gray pen strokes drawn on the dark GTK note canvas are automatically inverted to **crisp black / dark charcoal**, while vivid blue ink remains blue!
- **`09_light_theme_dynamic_note.png`** `[INTENDED]`
  - Dynamic note page in Light GTK theme renders with clean light GTK background, crisp dark GTK text, legible accent/chrome, AND automatically inverts white/light-gray ink strokes (drawn in Dark GTK) to crisp black/dark charcoal while preserving vivid colors (blue).

## Phase 1: Drawing, Selection Transform Handles, Stroke Styles, Geometry Tools & Laser Pointer

- **`11_select_lasso_transform_handles.png`** `[INTENDED]`
  - When `Select` is active, Section 2 of the Right Inspector swaps from `WIDTH` to `SELECT` (`Rect` | `Lasso` and `Flip H` | `Flip V` | `Dup`) with crisp `0px` edges and zero overlapping/clipped text.
  - Selected strokes & shapes show a crisp dashed bounding box, 4 corner scale handles, and a top-center vertical stem + rotation knob.
  - The floating Quick Action Bar (`[To Text] [To Math] [+Stamp]`) sits cleanly above the top-center rotation knob with zero overlap.
- **`12_stroke_styles_fill_pressure_popup.png`** `[INTENDED]`
  - Pen strokes render clearly as `Solid`, `Dashed`, `Dotted`, and angled flat-nib `Calligraphy`; shapes render with `Dashed`/`Dotted` outlines and translucent fill.
  - Right Inspector displays `[Fill]` in the `SHAPES` header and `Solid` | `Dash` | `Dot` | `Callig` in the `WIDTH` section with zero overlap.
  - The centered `0px` `PRESSURE CURVE` modal popup renders cleanly clear of Left Rail and Right Inspector with cubic Bézier curve, draggable control handles, live thickness-preview stroke, and `Soft` / `Linear` / `Firm` / `Done` buttons.
- **`13_geometry_tools_ruler_protractor.png`** `[INTENDED]`
  - When `Geometry` is active in the Left Tool Rail (9 tools total, crisp monochrome set-square icon), Section 0 of the Right Inspector swaps from `SHAPES` to `GEOMETRY` (`Ruler`, `Set Sq`, `Protr.`, `Hide`) with zero overlap.
  - The semi-transparent `0px` Ruler overlay renders with cm/mm tick marks, angle readout (`15.0°`), rotation knob, snapped stroke along the edge, and live `"7.8 cm (78 mm)  15.0°"` measurement pill.
- **`14_laser_pointer_trail.png`** `[INTENDED]`
  - `Laser` tool icon is highlighted in the Left Tool Rail; vivid glowing red + white-core laser trails render smoothly over the PDF canvas without mutating or dirtying the document.

## Phase 2: Unified `= Plot` (LaTeX + 2D Vector Plot) & Extended Pure-Rust CAS

- **`15_unified_latex_plot_with_hw_preview.png`** `[INTENDED]`
  - Focused unified box displays the crisp LaTeX equation header (`f(x) = x^2 - 2; g(x) = x`), a sharp `0px` divider, and the 2D multi-curve vector plot (blue parabola + red line, gridlines, axes with arrowheads, numeric ticks, legend) as **ONE single unified object** with top-middle Move grip, top-right `x` delete, and top-left + bottom-right resize handles.
  - Floating Quick Action Bar (`[Zoom -] [Zoom +] [Hide Plot] [Revert Ink]`) sits cleanly above the top handles with zero overlap.
  - The `"Original Handwriting (Math)"` preview card sits cleanly clear of the unified plot box, handles, and Quick Action Bar (zero collision!).
  - The second unified plot (`y = 1/x`) renders two crisp disconnected hyperbolic branches across `x = 0` with ZERO vertical asymptote streak!
- **`16_extended_cas_solve_matrix_units.png`** `[INTENDED]`
  - Focused equation `$x^2 - 5x + 6 = 0$` displays `[= Solve]` cleanly above its Move/Delete handles with zero overlap.
  - `\begin{cases}` renders with a crisp tall left curly brace (`{`), `\begin{pmatrix}` and `\begin{vmatrix}` render with sharp aligned columns and delimiters, and physical units (`98.1 N`, `10 V`, `27.777778 m/s`) render legibly in LaTeX typography.

## Phase 3: Manual Margin Crop, Smart Spread + Hover Thumbnails, Standalone Notebooks & STEM Grids, Multi-Layer Annotations

- **`17_margin_crop_restore_expand_popover.png`** `[INTENDED]`
  - Cropped PDF page strictly clips underlying PDF content at the cropped edge (zero red bleed from the cropped-away right zone!).
  - Dragging a cropped edge outward shows the crisp `0px` inline choice popover (`CROPPED EDGE (+110 pt)`, `Restore PDF (Uncrop)`, and `Blank` / `Dots` / `Ruled` / `Graph` guide buttons) cleanly clear of the Left Rail, Right Inspector, and Bottom Statusline with zero overlap or text clipping.
- **`18_smart_spread_and_pages_hover_thumb.png`** `[INTENDED]`
  - Smart size-aware multi-page spread packs Page 1 and Page 2 (standard A4) side-by-side, stacks compact Pages 3 & 4 vertically beside Page 5 (Cornell A4), and gives wide landscape Page 6 its own centered row.
  - Hovering Page 2 in the Right Inspector `PAGES` list displays the crisp `0px` floating thumbnail preview card (`Page 2  595x842 pt`) immediately left of the Right Inspector with zero overlap against Left Rail, Right Inspector, or Bottom Statusline.
- **`19_welcome_launcher_and_stem_grids.png`** `[INTENDED]`
  - Left side: Empty-launch GTK-themed `0px` Welcome Launcher displays crisp `Open PDF` and `Create Note` cards with monochrome wireframe icons, `Quit` button, and `RECENT DOCUMENTS` list with zero overlap or clipping.
  - Right side: All 4 specialty STEM grids (`Cornell`, `HexGrid`, `Isometric`, `Millimeter`) render cleanly with sharp vector geometry and legible headings.
- **`20_layers_panel_selective_visibility.png`** `[INTENDED]`
  - Floating `0px` `LAYERS` panel sits cleanly to the right of the Left Tool Rail (which highlights the `Layers` wireframe button) with `Base Notes`, `Solutions` (`L` locked, `E` off), and `Hidden Draft` (`V` off), `[+]`, `[V]`, `[L]`, `[E]`, `[R]`, `[x]` controls, and footer legend — zero overlap with Left Rail, Right Inspector, or Statusline.
  - Bottom statusline displays `[L: Solutions]` when > 1 layer exists.
  - Visible layers (blue Base Notes + red Solutions) render crisply while the hidden green draft layer produces zero pixels on the canvas.

## Phase 4: Placed SVG/Image Transforms, Fuzzy Quick Switcher & Folder Search, Visual/Text PDF Diff Mode, and Vector Signatures

- **`21_placed_image_svg_crop_rotate_opacity.png`** `[INTENDED]`
  - Placed vector SVG graphics render crisply at high DPI with rotation (`-12°`), custom opacity (`80%`/`85%`), and clean `crop_uv` clipping.
  - Selected placed image shows dashed selection bounds, 4 corner scale handles, top-center rotation knob, and 4 thick accent edge-crop bars when Crop mode is active.
  - Floating Quick Action Bar (`[-] [85%] [+] [Crop] [Reset Crop] [Delete]`) clears the top-center rotation knob and stays clear of Left Rail and Right Inspector (zero overlap).
- **`22_quick_switcher_and_folder_search.png`** `[INTENDED]`
  - Left half: Centered `0px` GTK-themed `Files` Quick Switcher (`Ctrl+P` / `:recent`) shows fuzzy-filtered recent/folder PDFs with `[OPEN]` / page-count badges and clear highlight on the selected row.
  - Right half: `Search Folder` tab (`Ctrl+Shift+F` / `:grep`) displays cross-document filename, page number, and matched snippets with zero overlap against the bottom statusline.
- **`23_pdf_visual_and_text_diff_mode.png`** `[INTENDED]`
  - Top `0px` Diff Mode toolbar (`[Side-by-Side | Overlay | Text Diff]  [Prev] [Next]  [+4 / -2  1/2 chg]  [Close]`) sits cleanly centered between Left Rail and Right Inspector with zero overlap against Left Rail, Right Inspector, or Bottom Statusline.
  - Paired pages display `A:` / `B:` headers with red/green accent bars and translucent red (removed) / green (added) word-diff highlights cleanly aligned on the pages.
- **`24_signature_pad_and_auto_selected_signature.png`** `[INTENDED]`
  - Left half: Centered `0px` `SIGNATURES` modal shows high-contrast white signing pad with baseline guide & `X` marker, pressure-sensitive cursive signature strokes, Black/Blue/Navy ink chips, `[Clear]`, Name input, `[Save Signature]`, `[+ Today's Date]`, and saved signature gallery card with live vector preview + `[Place]`/`[x]`.
  - Right half: Placed signature is immediately auto-selected in `Select` tool with full `#2` transform handles (dashed bbox, 4 corner scale handles, top-center rotation knob) ready for instant resize/rotate/recolor.
