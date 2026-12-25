# Glossary

## Terms

- **Fillable Field**: A detected or manually created region on a PDF page where the user or an AI agent is meant to enter a response (e.g., an empty line, dotted underline, box, or checkbox), with a stable ID and associated surrounding OCR context.
- **Margin Expansion**: Extra blank canvas appended to one or more sides of a PDF page for drawing, notes, or figures, which resizes the exported PDF page geometry while keeping the original page content intact.
- **Original Backup**: A hidden unmodified copy of the imported PDF kept so edits can be revisited or rebuilt non-destructively even after saving a shareable PDF.
- **Proposed Fill**: Content submitted for a Fillable Field by an external AI agent via the MCP server, held visibly distinct from user-authored content until accepted, edited, or rejected.
- **Sidecar Overlay**: Hidden companion metadata stored alongside a document for Covalence-specific state (OCR data, Fillable Fields, vector strokes, shapes, Margin Expansions) that does not map losslessly into standard PDF structures.
