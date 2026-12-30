---
name: visual-qa
description: >-
  On-demand interactive Visual QA & UI collision-verification suite for Covalence.
  Runs the fast native Rust headless screenshot/collision harness and dispatches parallel
  Helium sub-agents to visually inspect every UI state against `.agents/visual_qa/checks.md`.
  ONLY activate when the user explicitly asks to run, verify, or update visual QA checks.
---

# Covalence Visual QA Agent Suite (Helium Sub-Agents)

> **Activation Rule:** Do NOT run this suite automatically on every tiny edit. Run it ONLY when the user asks to visually verify Covalence, run the bug/visual-QA suite, or add/update visual checks.

## Fast Execution Procedure (< 30 seconds total)

### 1. Run the Native Rust Headless Harness (~1–2 seconds)
```bash
nix develop path:. --command cargo run --release --example visual_qa
```
This simulates clicks, strokes, Quick Actions, math conversions, post-page notes, dark/light GTK themes, and PDF exports, outputting:
- PNG screenshots in `.agents/visual_qa/screenshots/`
- Programmatic bounding-box collision & contrast results in `.agents/visual_qa/report.json`

Read `.agents/visual_qa/report.json` and `.agents/visual_qa/checks.md`.

### 2. Dispatch Parallel Helium Sub-Agents to Visually Inspect Screenshots
Split the screenshots into 3–4 small parallel batches (2–4 PNGs per sub-agent) and invoke read-only `research` sub-agents pinned to **`Model: "Gemini Helium (Medium)"`**:

- **Batch A (`Visual QA - Chrome & Overlays`)**: `01_main_casual_ui.png`, `02_math_convert_quick_actions.png`, `05_text_selection_formatting_bar.png`, `10_ink_selection_direct_calculate_bar.png`
- **Batch B (`Visual QA - Handwritten Math`)**: `03_direct_ink_calculate_handwritten.png`, `04_handwritten_math_showcase.png`
- **Batch C (`Visual QA - Notes, GTK & Export`)**: `06_after_last_page_gap_pill.png`, `07_dynamic_note_gtk_dark.png`, `08_dynamic_note_export_white_inverted.png`, `09_light_theme_dynamic_note.png`

Instruct each Helium sub-agent to:
1. Call `read_file` on each assigned PNG (`ImageOptions: { MediaResolution: "high" }`) and compare against `.agents/visual_qa/checks.md`.
2. Explicitly check for:
   - Any overlapping / colliding UI panels, pills, buttons, cards, or text-box handles
   - Clipped or truncated text / icons / math symbols
   - Low contrast / unreadable ink or text on dark or light backgrounds
   - Missing expected elements or unintended artifacts
3. Return a crisp bulleted verdict per screenshot: `PASS`, `FAIL (concrete bug)`, or `NEEDS-REVIEW (ambiguous — ask user if intended)`.

### 3. Report & Triage With the User
- Summarize programmatic collision checks + Helium visual findings concisely.
- For any `FAIL` clearly violating an `[INTENDED]` check in `.agents/visual_qa/checks.md`, propose or apply a targeted fix and re-run.
- For any `NEEDS-REVIEW` visual behavior, ask the user directly: *"Is this intended or unintended?"* and record their decision in `.agents/visual_qa/checks.md` (and add a new scenario to `examples/visual_qa.rs` if it's a new regression check!).
