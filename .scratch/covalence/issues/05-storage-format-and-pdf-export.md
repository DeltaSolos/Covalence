# Storage Format, Original Backup, and Shareable PDF Export

Type: grilling
Status: resolved
Blocked by: 01

## Question

Lock how Covalence saves, backs up, and exports documents so that **saved PDFs are immediately shareable with people who do not have Covalence** while preserving rich Covalence state:

1. **Hidden original backup**: exact naming/location convention (e.g., `.<filename>.covalence.orig.pdf` vs. central app data dir vs. sibling hidden folder), and when it is created/updated/cleaned up.
2. **Hidden sidecar format**: JSON vs. compact binary (CBOR/MessagePack/custom) for storing OCR output, Fillable Field geometry & IDs, vector strokes, shapes, Margin Expansions, and edit history.
3. **Baking into the saved PDF**: which elements are flattened as visual PDF content vs. PDF annotations/AcroForm fields vs. invisible OCR text layer, and how resized pages (`MediaBox`/`CropBox`) are written.
4. **Re-opening behavior**: how Covalence reconciles a saved PDF with its sidecar/backup if the PDF was edited externally or moved.

## Answer

Locked:
1. **Original Backup**: hidden sibling `.covalence/<filename>.orig.pdf` created next to the live shareable PDF.
2. **Sidecar Overlay**: compact **versioned binary format** (with delta/packed encoding for strokes `[x, y, pressure, tilt]` and optional `zstd` compression) for minimum disk footprint and fastest load/save; MCP exposes structured views rather than reading the raw sidecar directly.
3. **Baking on save**: rebuild cleanly from Original Backup — per-page **Margin Expansions** resize `MediaBox`/`CropBox` with white background; **inserted blank canvas pages** between/after PDF pages export as real blank pages; accepted Fillable Field text, vector strokes, and shapes bake as crisp PDF vector/text content; scanned pages get invisible OCR text (`FPDF_TEXTRENDERMODE_INVISIBLE`); unaccepted **Proposed Fills** stay exclusively in the Sidecar Overlay and never leak into shared PDFs.
4. **External edit safety**: store SHA-256 hashes of both Original Backup and last-exported PDF in the sidecar; warn and refuse silent overwrite on mismatch.

Graduated [Margin Expansion, Inserted Canvas Pages, and Resizing UX](11-margin-expansion-and-inserted-pages.md).
