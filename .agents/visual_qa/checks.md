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
