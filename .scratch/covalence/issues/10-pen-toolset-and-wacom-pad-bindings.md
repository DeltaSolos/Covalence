# Pen Toolset Ergonomics and Wacom Intuos S Pad Bindings

Type: grilling
Status: resolved

## Question

With direct `wayland-client` + `zwp_tablet_manager_v2` locked, finalize the stylus and pad UX:

1. **Drawing tools**: pen, highlighter, eraser (tip/side-button/eraser-mode mapping), stroke width/color presets, and pressure curve tuning.
2. **Wacom Intuos S Pad ExpressKeys**: default actions for the 4 physical buttons on the pad (e.g., undo, mode toggle, eraser toggle, quick-shape radial menu) and whether they are user-remappable.
3. **Quick figures/shapes**: exact v1 palette (line, arrow, rectangle, circle, coordinate axes/grid), insertion gesture (drag-to-place vs. snap-to-drawn), and alignment/snapping rules.
4. **Hover & palm/pointer behavior**: hover cursor preview, whether keyboard Vim mode auto-switches to Draw on pen tip down (and back on key press).

## Answer

Locked:
1. **Tools**: **Pen** (pressure-sensitive vector width), **Highlighter** (translucent under text), and **Partial/Segment Eraser** (splits/erases only the intersected portion of a stroke within the eraser radius — **never** deletes the whole stroke). Color + width presets on Pen/Highlighter; width-only on Eraser.
2. **Wacom Intuos S Pad ExpressKeys** (all remappable in config): (1) Undo, (2) Pen ↔ Eraser toggle, (3) Shape/Figure Picker, (4) Normal ↔ Pen mode toggle.
3. **Quick figures & selection**: Line, Arrow, Rectangle, Circle/Ellipse, Coordinate Axes/Grid (drag-to-place + `Shift`/hold snapping), plus click/drag **Select** tool that selects strokes/figures to move only when **≥90%** of the object lies inside the dragged selection box.
4. **Hover & auto-mode**: stylus tip down auto-enters `Pen` mode; `Esc`/Vim nav returns to `Normal`; lightweight hover cursor shows active tool/size/color.
