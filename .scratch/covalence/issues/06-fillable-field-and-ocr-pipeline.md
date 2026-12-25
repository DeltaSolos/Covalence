# Fillable Field Model and Detection Pipeline

Type: grilling
Status: resolved
Blocked by: 03

## Question

Using the findings from the local OCR and blank-field detection research ticket, lock the **Fillable Field** data model and lifecycle:

1. **Field types**: text line, multi-line text area, table cell, checkbox, drawing/math box — which are in v1?
2. **Stable IDs & surrounding context**: how each field gets a deterministic ID and attaches its prompt/label text (for both human labels and MCP agents).
3. **Detection trigger & caching**: run automatically on first import, lazily per page, or on demand; how re-running detection preserves manually edited/added fields.
4. **Manual overrides**: how the user creates, resizes, splits, merges, retypes, or deletes a Fillable Field when detection misses or misclassifies one.

## Answer

Locked:
1. **v1 Fillable Field types**: Single-line Text, Multi-line Text Area, Table Cell, Checkbox, and Drawing/Math Box. **Pen works anywhere** on the page or expanded margin regardless of field type; Drawing/Math Box serves as an optional hint/space (and can still hold editable text if desired).
2. **Stable IDs & context**: deterministic ID from `(page_index, quantized_bbox, field_type)` + nearest label (left for lines, right for checkboxes, header+row for table cells) and nearest preceding prompt/question heading.
3. **Detection trigger & caching**: instant open; background hybrid cascade prioritizing the visible page, cached in the binary Sidecar Overlay; show a subtle completion notification (e.g., "PDF scanned — fields ready"); manual re-run preserves user-created, edited, or deleted fields.
4. **Full manual overrides**: add, move/resize, retype, split/merge, and delete/ignore any Fillable Field.
