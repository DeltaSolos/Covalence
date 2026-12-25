# Vim Motions and Minimal Editing UX

Type: grilling
Status: resolved
Blocked by: 06

## Question

Lock the modal keyboard UX and minimal visual chrome for navigating and editing a document:

1. **Modes**: Normal, Insert (inside a Fillable Field), Visual/Select, Draw (pen/shapes) — how modes map cleanly between keyboard and Wacom stylus.
2. **Navigation motions**: jumping between Fillable Fields (`j`/`k`, `Tab`/`Shift-Tab`, `gg`/`G`, search `/`, hint/jump labels), scrolling pages, zooming, and panning into expanded margins.
3. **Minimal UI chrome**: what is visible by default (page + minimal statusline? floating radial/corner palette for pen & shapes?) and what stays hidden until summoned.
4. **Text box typography**: automatic font sizing to fit detected line height/width, baseline alignment on dotted/solid lines, wrapping in multi-line areas.

## Answer

Locked:
1. **Five modes**: `Normal`, `Insert` (`i`/`a`/`Enter`, `Space` toggles Checkbox), `Pen` (`p` from Normal or auto-switch on stylus tip down), `Visual`/`Select` (`v`), and `Command` (`:`). `Esc` always returns to `Normal`.
2. **Navigation**: `j`/`k` (and `Tab`/`Shift-Tab`) move next/prev Fillable Field in reading order; `h`/`l` move horizontally across side-by-side fields/table cells; **`J`/`K`** jump next/prev **page**; `gg`/`G` first/last (with count e.g. `3G`); `f` hint labels; `/` search OCR & labels; `+`/`-`/`=` zoom.
3. **Minimal chrome**: PDF canvas + single thin GTK-themed statusline (mode, page `X/Y`, zoom, scan status, pending Proposed Fills). Small floating **Pen mode palette** (colors, stroke width/brush, shapes/forms) appears only while in Pen mode.
4. **Typography**: baseline-aligned, auto-shrink with floor, word-wrap in multi-line boxes/table cells; default font matches surrounding PDF font when detectable, with a config option to override with a fixed user default font.
