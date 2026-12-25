# Margin Expansion, Inserted Canvas Pages, and Resizing UX

Type: grilling
Status: resolved

## Question

With per-page `MediaBox`/`CropBox` resizing and inserted blank canvas pages locked in storage/export, finalize the user experience:

1. **Margin expansion directions & scope**: expand per-page vs. document-wide, independent left/right/top/bottom padding, drag-to-expand handle vs. keyboard/command sizing.
2. **Visual boundary**: how to show the subtle edge between the original PDF page and the added white canvas while editing (while keeping the exported PDF seamless white).
3. **Inserted blank canvas pages**: inserting a blank page before/after the current page (or between pages), default size/orientation (match adjacent page vs. infinite-feeling expandable sheet), and whether background grid/dots/lines are editor-only guides or optional on export.
4. **Reordering/deleting inserted pages** without ever touching original PDF pages.

## Answer

Locked:
1. **Margin expansion & settings**: per-page drag handles on all 4 sides (drag out and in) + `:expand` / `:expand-all`. Two optional settings: **(a) auto-expand** when a user-created text box extends past the page edge, and **(b) side-canvas mode** (configurable left/right double-page margin automatically present for instant drawing).
2. **Seamless white boundary**: **no dashed border** or guide line marking the old page edge — clean solid white in both editor and exported PDF (which simply has different page sizes per page).
3. **Inserted blank canvas pages**: `:new-page [HxW]` / `:new-page-before [HxW]` (and MCP `insert_blank_page` with optional `height`/`width`) default to matching the adjacent page size, remain freely expandable, and support optional guides (blank, dot grid, ruled, graph — editor-only by default, optionally exported).
4. **Safety & permissions**: inserted blank pages can be reordered/deleted (`:move-page`, `:del-page`) while **original PDF pages stay protected**. The MCP agent may **never delete pages or existing user content without explicit human permission**.
