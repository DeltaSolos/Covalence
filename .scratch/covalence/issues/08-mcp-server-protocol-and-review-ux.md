# Local MCP Server Protocol and Review UX

Type: grilling
Status: resolved
Blocked by: 06

## Question

Lock the contract for Covalence's built-in **MCP server** so external AI agents can understand a document and fill in parts of it safely:

1. **Transport & lifecycle**: stdio vs. Unix domain socket (how an external AI client connects to the currently open Covalence instance vs. opening a PDF headless).
2. **Tools & resources exposed**:
   - Reading document overview, page OCR text, surrounding context, previously filled answers, and empty Fillable Fields.
   - Writing **Proposed Fills** to specific field IDs (single or batch).
   - Optional: triggering OCR/detection or adding annotations/notes on expanded margins.
3. **Human-in-the-loop review UX**: how Proposed Fills are visually distinguished from human-typed fills, and how the user accepts, edits, rejects, or undoes them via Vim motions or pen/UI.
4. **Context window efficiency**: pagination/scoping so large PDFs don't flood the AI agent's context.

## Answer

Locked:
1. **Transport**: `covalence --mcp` (stdio) attaching to the live GUI over `$XDG_RUNTIME_DIR/covalence.sock`, falling back to headless Sidecar Overlay mode when no GUI is running.
2. **Live-synced tools**: `get_document_overview`, `get_page_context(page)`, `search_document(query)`, `propose_fills(fills[])`, `propose_shapes(shapes[])` (structured vector lines, labeled nodes/boxes, **connected arrows/connectors for mind maps & diagrams** like draw.io MCP, circles, highlights, math/plot axes — **not** raw freehand scribbles), `insert_blank_page(after_page)`, and `trigger_scan(page?)`. Reflects both OCR-detected and human-added/edited fields in real time.
3. **Review UX**: GTK accent tint + dashed underline; never baked into saved PDF until accepted. Vim chords `]p`/`[p`, `ga` accept, `gr` reject, `i` edit/accept, **plus a Vim `:copen`-style review list** showing every AI proposal across the document.
4. **Scoping & optional `:ask`**: page-scoped/filtered responses by default. Optional `:ask <pages> <prompt>` command binds to a user-configured OpenAI-compatible API endpoint (reusing the same tool layer; still no bundled LLM).
