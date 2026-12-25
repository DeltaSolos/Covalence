# 05 — Model Hot Paths: 200Hz Eraser Cloning, Uncached Stroke BBox, Per-Char Style Allocs & Undo Bloat

- **Branch:** `opt/05-model-hotpaths`
- **Owned Files:** `src/model/document.rs`, `src/model/stroke.rs`, `src/model/shape.rs`, `src/model/shape_recognize.rs`, `src/model/field.rs`, `src/model/page.rs`, `src/model/undo.rs`
- **Severity:** CRITICAL (20x–200x CPU + RAM churn)

## Baseline Flamegraph Evidence
- `model::erase_at_live_600_strokes`: **0.191 ms/tick**, **1,466.5 KiB (1.47 MB!!)** & **829 allocs PER SINGLE ERASER TICK** (~293 MB/s churn at 200 Hz!)
- `model::field_style_at_char_loop`: **0.017 ms**, **440 heap allocs** per 200-char field!
- `model::recognize_or_smooth_240pts`: **0.002 ms**, **11.3 KiB** per stroke (recursive `Vec` allocs & sorts).
- `size_of::<UndoAction>()`: **272 bytes** (`Vec::remove(0)` shifts ~140 KB per push once full).

## Root Causes
1. **`erase_at_live` clones every untouched stroke (`src/model/document.rs:532-610`):** On any hit, deep-clones `page.strokes[..idx]` and every subsequent untouched stroke! Replace with `std::mem::take(&mut page.strokes)` + `.into_iter()` move (zero clones of untouched strokes!).
2. **`begin_erase_session` deep-clones ALL strokes & shapes on pen-down (`src/model/document.rs:462-527`):** Lazily snapshot only touched original strokes/shapes on first modification inside `erase_at_live`, avoiding full-page clones and 3 `HashSet` diffs on lift.
3. **Uncached `Stroke::bounding_box` & per-segment heap `Vec` (`src/model/stroke.rs:78-311`):** Every erase/select tick scans all points of all strokes and allocates `Vec::with_capacity(2)` + sorts inside `segment_circle_intersections`. Return a stack `([f32; 2], usize)` without sorting, add fast bbox culling to `containment_in` & `Shape::containment_in`, and use squared-distance checks (avoiding `sqrt`).
4. **Per-char heap allocations in `FillableField::style_at_char` (`src/model/field.rs:103-112, 330-388, 537-554`):** `FontFamilyHint::from_pdf_font_name` allocates `name.to_ascii_lowercase()` on every call -> use zero-alloc ASCII case-insensitive substring matching; add a zero-alloc `style_at_char_borrowed` / run-based iterator; add a 2-byte fast-path (`!v.contains('$') && !v.contains('\\')`) in `has_math_content`.
5. **`UndoStack` & `Document::apply_forward/inverse` (`src/model/undo.rs:10-167`, `src/model/document.rs:989-1303`):** Switch `UndoStack` and `ink_dirty_log` from `Vec::remove(0)` to `VecDeque::pop_front()`, use `HashSet` when `K > 8` in `apply_forward`/`apply_inverse`, keep public `UndoAction` API intact (or box internal large fields safely without breaking external callers).
6. **`PageState::active_fields` & `merge_scan_results` (`src/model/page.rs:186-244`):** Skip sorting in `active_fields()` when already sorted in reading order; use Y-sorted sweep in `merge_scan_results`.
7. **`recognize_or_smooth` (`src/model/shape_recognize.rs:23-580`):** Eliminate recursive `Vec` allocs in `rdp_simplify` (use index stack + squared distance), hoist `count_near_right_angles`, use `select_nth_unstable_by` + squared distance in `percentile_dist_to_polygon`, remove redundant `to_vec()` clones.

## Optimization Targets
- **10x–50x** faster `erase_at_live_600_strokes` and **>95% reduction** in heap bytes/allocs per erase tick (`1,466 KiB` -> `< 50 KiB`!).
- **5x–20x** faster `field_style_at_char_loop` & **>90% fewer** allocations.
- **3x–10x** faster `recognize_or_smooth` & O(1) `UndoStack` ring eviction.
