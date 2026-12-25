use serde_json::{json, Value};

use crate::engine::{OcrBackend, PdfEngine};
use crate::model::{
    Document, FieldId, FieldType, McpPolicy, OcrWord, PageGuide, PageKind, PageState,
    ProposedFill, Rect, Shape, ShapeKind,
};

const DEFAULT_MAX_SEARCH_RESULTS: usize = 20;
const HARD_MAX_SEARCH_RESULTS: usize = 100;
const DEFAULT_DIAGRAM_COLOR: [u8; 4] = [37, 99, 235, 255];
const DEFAULT_HIGHLIGHT_COLOR: [u8; 4] = [250, 204, 21, 96];
const DEFAULT_STROKE_WIDTH: f32 = 1.5;

/// Returns JSON schemas for all 7 MCP tools (shared by live IPC, stdio MCP, and `:ask`).
pub fn tool_definitions_json() -> Value {
    json!([
        {
            "name": "get_document_overview",
            "description": "Return a compact document overview including file name, page count, scanned pages, fillable field counts, pending proposals, and brief per-page summaries.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "get_page_context",
            "description": "Return page-scoped context for a single 1-indexed page: dimensions, margins, reconstructed OCR text lines, active fillable fields with current values/proposals, and existing shapes summary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-indexed page number."
                    }
                },
                "required": ["page"],
                "additionalProperties": false
            }
        },
        {
            "name": "search_document",
            "description": "Case-insensitive substring search across OCR text, field labels, prompts, and filled values. Returns compact page-scoped snippets and matching field IDs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Search substring (case-insensitive)."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of results to return (default 20)."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "propose_fills",
            "description": "Submit proposed values/check states for fillable fields. Proposals are held visibly distinct until accepted by the user and are never baked into the PDF directly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fills": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "field_id": { "type": "string" },
                                "value": { "type": "string" },
                                "checked": { "type": "boolean" },
                                "rationale": { "type": "string" },
                                "agent": { "type": "string" }
                            },
                            "required": ["field_id"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["fills"],
                "additionalProperties": false
            }
        },
        {
            "name": "propose_shapes",
            "description": "Submit structured vector diagram primitives (line, arrow with optional from_id/to_id connectors, box/rectangle/node, ellipse, highlight, axes/coordinate_axes). Freehand scribbles and strokes are explicitly rejected. All shapes are marked proposed=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "shapes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "page": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "1-indexed target page number."
                                },
                                "id": { "type": "string" },
                                "kind": {
                                    "type": "string",
                                    "enum": [
                                        "line",
                                        "arrow",
                                        "box",
                                        "rectangle",
                                        "node",
                                        "ellipse",
                                        "highlight",
                                        "axes",
                                        "coordinate_axes"
                                    ]
                                },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "w": { "type": "number" },
                                "h": { "type": "number" },
                                "width": { "type": "number" },
                                "height": { "type": "number" },
                                "rect": {
                                    "type": "object",
                                    "properties": {
                                        "x": { "type": "number" },
                                        "y": { "type": "number" },
                                        "w": { "type": "number" },
                                        "h": { "type": "number" }
                                    },
                                    "required": ["x", "y", "w", "h"]
                                },
                                "x1": { "type": "number" },
                                "y1": { "type": "number" },
                                "x2": { "type": "number" },
                                "y2": { "type": "number" },
                                "from_id": { "type": "string" },
                                "to_id": { "type": "string" },
                                "label": { "type": "string" },
                                "rounded": { "type": "boolean" },
                                "fill": {},
                                "color": {},
                                "stroke_width": { "type": "number" },
                                "x_min": { "type": "number" },
                                "x_max": { "type": "number" },
                                "y_min": { "type": "number" },
                                "y_max": { "type": "number" },
                                "grid_step": { "type": "number" },
                                "x_label": { "type": "string" },
                                "y_label": { "type": "string" },
                                "rationale": { "type": "string" }
                            },
                            "required": ["page", "kind"]
                        }
                    }
                },
                "required": ["shapes"],
                "additionalProperties": false
            }
        },
        {
            "name": "insert_blank_page",
            "description": "Insert a blank canvas page after the given 1-indexed page (0 inserts before page 1). Defaults to adjacent page dimensions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "after_page": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "1-indexed page number after which to insert (0 = before page 1)."
                    },
                    "width": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Optional page width in points."
                    },
                    "height": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Optional page height in points."
                    },
                    "guide": {
                        "type": "string",
                        "enum": ["blank", "dot_grid", "ruled", "graph"],
                        "description": "Optional canvas guide pattern (default: blank)."
                    }
                },
                "required": ["after_page"],
                "additionalProperties": false
            }
        },
        {
            "name": "trigger_scan",
            "description": "Scan a specific 1-indexed page (or all unscanned original pages if omitted) for OCR text, fillable fields, and embedded images while preserving manual edits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-indexed page number. Omit to scan all unscanned original pages."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_page_image",
            "description": "Render and return a cropped PNG (base64-encoded) of a detected embedded image/diagram (by image_id from get_page_context), a custom page-point rect, or the full page for visual inspection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "page": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-indexed page number."
                    },
                    "image_id": {
                        "type": "string",
                        "description": "Optional image ID returned in get_page_context.images (e.g. 'p1_img1')."
                    },
                    "rect": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "w": { "type": "number" },
                            "h": { "type": "number" }
                        },
                        "required": ["x", "y", "w", "h"],
                        "description": "Optional custom crop rectangle in PDF page points."
                    },
                    "max_dim": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 2048,
                        "description": "Maximum pixel width/height of the returned PNG (default 1024)."
                    }
                },
                "required": ["page"],
                "additionalProperties": false
            }
        }
    ])
}

/// Pure tool dispatch shared by live GUI IPC, headless MCP mode, and `:ask`.
///
/// Enforces `doc.mcp_policy` and all safety invariants:
/// - Never bakes proposals to PDF.
/// - Never deletes pages.
/// - Never overwrites or deletes existing user content.
pub fn execute_tool_on_doc(
    doc: &mut Document,
    pdf_engine: Option<&dyn PdfEngine>,
    ocr_backend: Option<&dyn OcrBackend>,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    if doc.mcp_policy == McpPolicy::Never {
        return Err(
            "MCP access is disabled for this document (policy: never). Enable it in Covalence with `:mcp this_document` or `:mcp always`."
                .to_string(),
        );
    }

    match name {
        "get_document_overview" => tool_get_document_overview(doc),
        "get_page_context" => tool_get_page_context(doc, args),
        "search_document" => tool_search_document(doc, args),
        "propose_fills" => tool_propose_fills(doc, args),
        "propose_shapes" => tool_propose_shapes(doc, args),
        "insert_blank_page" => tool_insert_blank_page(doc, args),
        "trigger_scan" => tool_trigger_scan(doc, pdf_engine, ocr_backend, args),
        "get_page_image" => tool_get_page_image(doc, pdf_engine, args),
        other => Err(format!("unknown tool: {other}")),
    }
}

fn tool_get_document_overview(doc: &Document) -> Result<Value, String> {
    let file_name = doc
        .pdf_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    let mut scanned_pages = 0_usize;
    let mut total_fields = 0_usize;
    let mut filled_fields = 0_usize;
    let mut pages_summary = Vec::with_capacity(doc.pages.len());

    for (idx, page) in doc.pages.iter().enumerate() {
        if page.scanned {
            scanned_pages += 1;
        }
        let active = page.active_fields();
        let page_total = active.len();
        let page_filled = active.iter().filter(|f| !f.is_empty()).count();
        total_fields += page_total;
        filled_fields += page_filled;

        let first_heading = reconstruct_ocr_lines(&page.ocr_words)
            .into_iter()
            .map(|l| l.text)
            .find(|t| !t.trim().is_empty())
            .map(|t| truncate_chars(&t, 120));

        let mut entry = json!({
            "page": idx + 1,
            "kind": page_kind_str(page.kind),
            "width": page.base_width,
            "height": page.base_height,
            "scanned": page.scanned,
            "field_count": page_total,
            "filled_count": page_filled,
            "image_count": page.detected_images.len(),
            "first_heading": first_heading,
        });
        if let PageKind::BlankInserted { guide } = page.kind {
            entry["guide"] = json!(guide_name(guide));
        }
        pages_summary.push(entry);
    }

    Ok(json!({
        "file_name": file_name,
        "page_count": doc.pages.len(),
        "scanned_pages": scanned_pages,
        "total_fields": total_fields,
        "filled_fields": filled_fields,
        "empty_fields": total_fields.saturating_sub(filled_fields),
        "pending_proposals": doc.pending_proposal_count(),
        "mcp_policy": doc.mcp_policy.as_str(),
        "pages": pages_summary,
    }))
}

fn tool_get_page_context(doc: &Document, args: &Value) -> Result<Value, String> {
    let page_num = get_required_usize(args, "page")?;
    let page_idx = checked_page_index(page_num, doc.pages.len())?;
    let page = &doc.pages[page_idx];

    let ocr_lines: Vec<String> = reconstruct_ocr_lines(&page.ocr_words)
        .into_iter()
        .map(|l| l.text)
        .collect();

    let fields: Vec<Value> = page
        .active_fields()
        .into_iter()
        .map(|f| {
            let proposal = doc.proposal_for_field(&f.id).map(|p| {
                json!({
                    "id": p.id,
                    "value": p.value,
                    "checked": p.checked,
                    "rationale": p.rationale,
                })
            });
            let mut obj = json!({
                "id": f.id.0,
                "type": f.field_type,
                "rect": rect_json(f.rect),
                "label": f.label,
                "prompt": f.prompt,
                "is_empty": f.is_empty(),
                "proposal": proposal,
            });
            if f.field_type == FieldType::Checkbox {
                obj["checked"] = json!(f.checked);
            } else {
                obj["value"] = json!(f.value);
            }
            obj
        })
        .collect();

    let shapes: Vec<Value> = page.shapes.iter().map(shape_summary_json).collect();
    let images: Vec<Value> = page
        .detected_images
        .iter()
        .map(|img| {
            json!({
                "id": img.id,
                "rect": rect_json(img.rect),
                "pixel_width": img.pixel_width,
                "pixel_height": img.pixel_height,
                "caption": img.caption,
                "is_full_page_scan": img.is_full_page_scan,
            })
        })
        .collect();

    let mut result = json!({
        "page": page_num,
        "kind": page_kind_str(page.kind),
        "width": page.base_width,
        "height": page.base_height,
        "total_width": page.total_width(),
        "total_height": page.total_height(),
        "margins": {
            "top": page.margins.top,
            "right": page.margins.right,
            "bottom": page.margins.bottom,
            "left": page.margins.left,
        },
        "scanned": page.scanned,
        "ocr_lines": ocr_lines,
        "fields": fields,
        "images": images,
        "shapes": shapes,
    });
    if let PageKind::BlankInserted { guide } = page.kind {
        result["guide"] = json!(guide_name(guide));
    }
    Ok(result)
}

fn tool_search_document(doc: &Document, args: &Value) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required string argument: query".to_string())?;
    let query_trimmed = query.trim();
    if query_trimmed.is_empty() {
        return Err("query must not be empty".to_string());
    }
    let query_low = query_trimmed.to_ascii_lowercase();

    let max_results = match args.get("max_results") {
        None | Some(Value::Null) => DEFAULT_MAX_SEARCH_RESULTS,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "max_results must be a positive integer".to_string())?
            .clamp(1, HARD_MAX_SEARCH_RESULTS as u64) as usize,
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut total_matches = 0_usize;

    for (page_idx, page) in doc.pages.iter().enumerate() {
        let page_num = page_idx + 1;

        for line in reconstruct_ocr_lines(&page.ocr_words) {
            if line.text.to_ascii_lowercase().contains(&query_low) {
                total_matches += 1;
                if matches.len() < max_results {
                    matches.push(json!({
                        "page": page_num,
                        "kind": "ocr",
                        "snippet": snippet_around(&line.text, &query_low, 120),
                        "rect": rect_json(line.rect),
                    }));
                }
            }
        }

        for field in page.active_fields() {
            if let Some(ref label) = field.label {
                if label.to_ascii_lowercase().contains(&query_low) {
                    total_matches += 1;
                    if matches.len() < max_results {
                        matches.push(json!({
                            "page": page_num,
                            "kind": "field",
                            "matched_in": "label",
                            "field_id": field.id.0,
                            "snippet": snippet_around(label, &query_low, 120),
                            "rect": rect_json(field.rect),
                        }));
                    }
                }
            }
            if let Some(ref prompt) = field.prompt {
                if prompt.to_ascii_lowercase().contains(&query_low) {
                    total_matches += 1;
                    if matches.len() < max_results {
                        matches.push(json!({
                            "page": page_num,
                            "kind": "field",
                            "matched_in": "prompt",
                            "field_id": field.id.0,
                            "snippet": snippet_around(prompt, &query_low, 120),
                            "rect": rect_json(field.rect),
                        }));
                    }
                }
            }
            if !field.value.is_empty() && field.value.to_ascii_lowercase().contains(&query_low) {
                total_matches += 1;
                if matches.len() < max_results {
                    matches.push(json!({
                        "page": page_num,
                        "kind": "field",
                        "matched_in": "value",
                        "field_id": field.id.0,
                        "label": field.label,
                        "snippet": snippet_around(&field.value, &query_low, 120),
                        "rect": rect_json(field.rect),
                    }));
                }
            }
        }
    }

    Ok(json!({
        "query": query_trimmed,
        "total_matches": total_matches,
        "truncated": total_matches > matches.len(),
        "matches": matches,
    }))
}

fn tool_propose_fills(doc: &mut Document, args: &Value) -> Result<Value, String> {
    let fills = args
        .get("fills")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing required array argument: fills".to_string())?;

    let mut proposed = 0_usize;
    let mut unknown_field_ids: Vec<String> = Vec::new();
    let mut proposed_ids: Vec<String> = Vec::new();

    for (idx, item) in fills.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("fills[{idx}] must be an object"))?;
        let field_id_str = obj
            .get("field_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("fills[{idx}] missing required string field_id"))?;
        let field_id = FieldId(field_id_str.to_string());

        let page_index = doc
            .pages
            .iter()
            .position(|pg| pg.find_field(&field_id).is_some());

        let Some(page_index) = page_index else {
            unknown_field_ids.push(field_id_str.to_string());
            continue;
        };

        let value = match obj.get("value") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                return Err(format!("fills[{idx}].value must be a string, got {other}"));
            }
        };
        let checked = match obj.get("checked") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(other) => {
                return Err(format!(
                    "fills[{idx}].checked must be a boolean, got {other}"
                ));
            }
        };
        let rationale = obj
            .get("rationale")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let agent = obj
            .get("agent")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .or_else(|| Some("mcp".to_string()));

        let prop_id = format!("prop_{}_{}", field_id.0, doc.alloc_id());
        let proposal = ProposedFill {
            id: prop_id.clone(),
            field_id,
            page_index,
            value,
            checked,
            rationale,
            agent,
        };
        doc.upsert_proposed_fill(proposal);
        proposed_ids.push(prop_id);
        proposed += 1;
    }

    Ok(json!({
        "proposed": proposed,
        "proposed_ids": proposed_ids,
        "unknown_field_ids": unknown_field_ids,
    }))
}

fn tool_propose_shapes(doc: &mut Document, args: &Value) -> Result<Value, String> {
    let items = args
        .get("shapes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing required array argument: shapes".to_string())?;

    // Parse & validate the entire batch before mutating `doc` so invalid calls are atomic.
    let mut parsed: Vec<Shape> = Vec::with_capacity(items.len());
    let mut known_ids_per_page: Vec<Vec<String>> = doc
        .pages
        .iter()
        .map(|pg| pg.shapes.iter().map(|s| s.id.clone()).collect())
        .collect();

    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("shapes[{idx}] must be an object"))?;
        let page_num = obj
            .get("page")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| format!("shapes[{idx}] missing required integer argument: page"))?
            as usize;
        let page_idx = checked_page_index(page_num, doc.pages.len())
            .map_err(|e| format!("shapes[{idx}]: {e}"))?;

        let raw_kind = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("shapes[{idx}] missing required string argument: kind"))?;
        let kind_low = raw_kind.trim().to_ascii_lowercase();

        if matches!(
            kind_low.as_str(),
            "freehand" | "scribble" | "stroke" | "pen" | "ink" | "freehand_stroke" | "polyline"
        ) {
            return Err(format!(
                "shapes[{idx}]: shape kind '{raw_kind}' is rejected. Only structured vector primitives are allowed (line, arrow, box/rectangle/node, ellipse, highlight, axes/coordinate_axes)."
            ));
        }

        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("shape_{}", doc.alloc_id()));

        let stroke_width = obj
            .get("stroke_width")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_STROKE_WIDTH)
            .max(0.25);

        let default_color = if kind_low == "highlight" {
            DEFAULT_HIGHLIGHT_COLOR
        } else {
            DEFAULT_DIAGRAM_COLOR
        };
        let stroke_color = match obj.get("color") {
            None | Some(Value::Null) => default_color,
            Some(v) => parse_color(v).map_err(|e| format!("shapes[{idx}].color: {e}"))?,
        };

        let rationale = obj
            .get("rationale")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let label = obj
            .get("label")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let kind = match kind_low.as_str() {
            "line" => ShapeKind::Line {
                x1: req_f32(obj, "x1", idx)?,
                y1: req_f32(obj, "y1", idx)?,
                x2: req_f32(obj, "x2", idx)?,
                y2: req_f32(obj, "y2", idx)?,
            },
            "arrow" | "connector" | "edge" => {
                let from_id = obj
                    .get("from_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned);
                let to_id = obj
                    .get("to_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned);

                let has_explicit_coords = obj.contains_key("x1")
                    && obj.contains_key("y1")
                    && obj.contains_key("x2")
                    && obj.contains_key("y2");

                let (x1, y1, x2, y2) = if let (Some(ref fid), Some(ref tid)) = (&from_id, &to_id) {
                    let page_ids = &known_ids_per_page[page_idx];
                    if !page_ids.iter().any(|k| k == fid) {
                        if !has_explicit_coords {
                            return Err(format!(
                                "shapes[{idx}]: arrow from_id '{fid}' not found on page {page_num}"
                            ));
                        }
                    }
                    if !page_ids.iter().any(|k| k == tid) {
                        if !has_explicit_coords {
                            return Err(format!(
                                "shapes[{idx}]: arrow to_id '{tid}' not found on page {page_num}"
                            ));
                        }
                    }
                    (
                        opt_f32(obj, "x1").unwrap_or(0.0),
                        opt_f32(obj, "y1").unwrap_or(0.0),
                        opt_f32(obj, "x2").unwrap_or(0.0),
                        opt_f32(obj, "y2").unwrap_or(0.0),
                    )
                } else {
                    (
                        req_f32(obj, "x1", idx)?,
                        req_f32(obj, "y1", idx)?,
                        req_f32(obj, "x2", idx)?,
                        req_f32(obj, "y2", idx)?,
                    )
                };

                ShapeKind::Arrow {
                    x1,
                    y1,
                    x2,
                    y2,
                    from_id,
                    to_id,
                    label,
                }
            }
            "box" | "rectangle" | "rect" | "node" => {
                let rect = parse_rect(obj, idx)?;
                let rounded = obj
                    .get("rounded")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let fill = match obj.get("fill") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(parse_color(v).map_err(|e| format!("shapes[{idx}].fill: {e}"))?),
                };
                ShapeKind::Rectangle {
                    rect,
                    label,
                    fill,
                    rounded,
                }
            }
            "ellipse" | "circle" | "oval" => {
                let rect = parse_rect(obj, idx)?;
                let fill = match obj.get("fill") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(parse_color(v).map_err(|e| format!("shapes[{idx}].fill: {e}"))?),
                };
                ShapeKind::Ellipse { rect, label, fill }
            }
            "highlight" => ShapeKind::Highlight {
                rect: parse_rect(obj, idx)?,
            },
            "axes" | "coordinate_axes" => {
                let rect = parse_rect(obj, idx)?;
                let x_min = opt_f32(obj, "x_min").unwrap_or(-5.0);
                let x_max = opt_f32(obj, "x_max").unwrap_or(5.0);
                let y_min = opt_f32(obj, "y_min").unwrap_or(-5.0);
                let y_max = opt_f32(obj, "y_max").unwrap_or(5.0);
                if x_max <= x_min || y_max <= y_min {
                    return Err(format!(
                        "shapes[{idx}]: axes require x_max > x_min and y_max > y_min"
                    ));
                }
                let grid_step = opt_f32(obj, "grid_step").unwrap_or(1.0).max(0.1);
                let x_label = obj
                    .get("x_label")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| Some("x".to_string()));
                let y_label = obj
                    .get("y_label")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| Some("y".to_string()));
                ShapeKind::CoordinateAxes {
                    rect,
                    x_min,
                    x_max,
                    y_min,
                    y_max,
                    grid_step,
                    x_label,
                    y_label,
                }
            }
            other => {
                return Err(format!(
                    "shapes[{idx}]: unsupported shape kind '{other}'. Supported: line, arrow, box/rectangle/node, ellipse, highlight, axes/coordinate_axes."
                ));
            }
        };

        known_ids_per_page[page_idx].push(id.clone());
        parsed.push(Shape {
            id,
            page_index: page_idx,
            kind,
            stroke_color,
            stroke_width,
            proposed: true,
            rationale,
        });
    }

    let mut shape_ids = Vec::with_capacity(parsed.len());
    for shape in parsed {
        let id = shape.id.clone();
        doc.add_proposed_shape(shape)?;
        shape_ids.push(id);
    }

    Ok(json!({
        "proposed": shape_ids.len(),
        "shape_ids": shape_ids,
    }))
}

fn tool_insert_blank_page(doc: &mut Document, args: &Value) -> Result<Value, String> {
    let after_page = args
        .get("after_page")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "missing required integer argument: after_page".to_string())?
        as usize;
    if after_page > doc.pages.len() {
        return Err(format!(
            "after_page {after_page} out of range (document has {} pages; use 0 to insert before page 1)",
            doc.pages.len()
        ));
    }

    let width = match args.get("width") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let w = v
                .as_f64()
                .ok_or_else(|| "width must be a positive number".to_string())? as f32;
            if w <= 0.0 || !w.is_finite() {
                return Err("width must be a positive finite number".to_string());
            }
            Some(w)
        }
    };
    let height = match args.get("height") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let h = v
                .as_f64()
                .ok_or_else(|| "height must be a positive number".to_string())? as f32;
            if h <= 0.0 || !h.is_finite() {
                return Err("height must be a positive finite number".to_string());
            }
            Some(h)
        }
    };
    let guide = match args.get("guide") {
        None | Some(Value::Null) => PageGuide::Blank,
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "guide must be a string".to_string())?;
            PageGuide::from_str_opt(s).ok_or_else(|| {
                format!("unknown guide '{s}' (valid: blank, dot_grid, ruled, graph)")
            })?
        }
    };

    let inserted_idx = doc.insert_blank_page(after_page, width, height, guide);
    let page = &doc.pages[inserted_idx];
    Ok(json!({
        "page": inserted_idx + 1,
        "width": page.base_width,
        "height": page.base_height,
        "guide": guide_name(guide),
    }))
}

fn tool_trigger_scan(
    doc: &mut Document,
    pdf_engine: Option<&dyn PdfEngine>,
    ocr_backend: Option<&dyn OcrBackend>,
    args: &Value,
) -> Result<Value, String> {
    let pdf_engine = pdf_engine
        .ok_or_else(|| "trigger_scan requires an active PDF engine".to_string())?;
    let ocr_backend = ocr_backend
        .ok_or_else(|| "trigger_scan requires an active OCR backend".to_string())?;

    let mut targets: Vec<(usize, usize)> = Vec::new();
    let mut skipped_blank: Vec<usize> = Vec::new();

    match args.get("page") {
        None | Some(Value::Null) => {
            for (idx, pg) in doc.pages.iter().enumerate() {
                if !pg.scanned {
                    if let PageKind::Original { orig_page_index } = pg.kind {
                        targets.push((idx, orig_page_index));
                    }
                }
            }
        }
        Some(v) => {
            let page_num = v
                .as_u64()
                .ok_or_else(|| "page must be a positive 1-indexed integer".to_string())?
                as usize;
            let idx = checked_page_index(page_num, doc.pages.len())?;
            match doc.pages[idx].kind {
                PageKind::Original { orig_page_index } => targets.push((idx, orig_page_index)),
                PageKind::BlankInserted { .. } => skipped_blank.push(page_num),
            }
        }
    }

    let mut scanned_pages: Vec<Value> = Vec::with_capacity(targets.len());
    for (page_idx, orig_idx) in targets {
        let res = scan_single_page(&mut doc.pages[page_idx], page_idx, orig_idx, pdf_engine, ocr_backend);
        doc.dirty = true;
        scanned_pages.push(json!({
            "page": page_idx + 1,
            "words": res.words,
            "fields": res.fields,
            "is_scanned_image_page": res.is_scanned_image_page,
        }));
    }

    Ok(json!({
        "scanned_count": scanned_pages.len(),
        "pages": scanned_pages,
        "skipped_blank_pages": skipped_blank,
    }))
}

struct ScanSummary {
    words: usize,
    fields: usize,
    is_scanned_image_page: bool,
}

fn scan_single_page(
    page: &mut PageState,
    page_idx: usize,
    orig_idx: usize,
    pdf_engine: &dyn PdfEngine,
    ocr_backend: &dyn OcrBackend,
) -> ScanSummary {
    let digital = pdf_engine.extract_digital(orig_idx).ok();
    let has_digital_text = digital.as_ref().map_or(false, |d| d.chars.len() >= 8);
    let has_large_image = digital.as_ref().map_or(false, |d| d.has_large_image);

    // Fast path: skip rendering when digital PDF already has text; fall back to raster CV if needed.
    let rendered = if !has_digital_text || has_large_image {
        pdf_engine.render_page(orig_idx, 144.0).ok()
    } else {
        None
    };

    let mut scan = ocr_backend.scan_page(
        page_idx,
        page.base_width,
        page.base_height,
        digital.as_ref(),
        rendered.as_ref(),
    );

    if has_digital_text && scan.fields.is_empty() && rendered.is_none() {
        if let Ok(img) = pdf_engine.render_page(orig_idx, 144.0) {
            scan = ocr_backend.scan_page(
                page_idx,
                page.base_width,
                page.base_height,
                digital.as_ref(),
                Some(&img),
            );
        }
    }

    let word_count = scan.ocr_words.len();
    let is_scanned = scan.is_scanned_image_page;
    page.merge_scan_results_full(scan.ocr_words, scan.fields, scan.detected_images, is_scanned);

    ScanSummary {
        words: word_count,
        fields: page.active_fields().len(),
        is_scanned_image_page: is_scanned,
    }
}

fn tool_get_page_image(
    doc: &Document,
    pdf_engine: Option<&dyn PdfEngine>,
    args: &Value,
) -> Result<Value, String> {
    let pdf_engine = pdf_engine
        .ok_or_else(|| "get_page_image requires an active PDF engine".to_string())?;
    let page_num = get_required_usize(args, "page")?;
    let page_idx = checked_page_index(page_num, doc.pages.len())?;
    let page = &doc.pages[page_idx];

    let orig_idx = match page.kind {
        PageKind::Original { orig_page_index } => orig_page_index,
        PageKind::BlankInserted { .. } => {
            return Err("get_page_image is only supported on original PDF pages".to_string());
        }
    };

    let max_dim = args
        .get("max_dim")
        .and_then(|v| v.as_u64())
        .unwrap_or(1024)
        .clamp(64, 2048) as u32;

    let mut matched_id: Option<String> = None;
    let mut matched_caption: Option<String> = None;

    let crop_rect = if let Some(img_id) = args.get("image_id").and_then(|v| v.as_str()) {
        let img = page
            .detected_images
            .iter()
            .find(|i| i.id == img_id)
            .ok_or_else(|| format!("image_id '{img_id}' not found on page {page_num}"))?;
        matched_id = Some(img.id.clone());
        matched_caption = img.caption.clone();
        img.rect
    } else if let Some(r_val) = args.get("rect").and_then(|v| v.as_object()) {
        let x = r_val.get("x").and_then(|v| v.as_f64()).ok_or("rect.x required")? as f32;
        let y = r_val.get("y").and_then(|v| v.as_f64()).ok_or("rect.y required")? as f32;
        let w = r_val.get("w").and_then(|v| v.as_f64()).ok_or("rect.w required")? as f32;
        let h = r_val.get("h").and_then(|v| v.as_f64()).ok_or("rect.h required")? as f32;
        if w <= 1.0 || h <= 1.0 {
            return Err("rect width and height must be positive".to_string());
        }
        Rect::new(x, y, w, h)
    } else {
        Rect::new(0.0, 0.0, page.base_width, page.base_height)
    };

    let clamped = Rect::from_ltrb(
        crop_rect.x.clamp(0.0, page.base_width),
        crop_rect.y.clamp(0.0, page.base_height),
        crop_rect.right().clamp(0.0, page.base_width),
        crop_rect.bottom().clamp(0.0, page.base_height),
    );
    if clamped.w < 2.0 || clamped.h < 2.0 {
        return Err("crop rectangle lies outside page bounds".to_string());
    }

    // Target 200 DPI (scale = 200/72) capped so neither dimension exceeds max_dim
    let mut scale = 200.0_f32 / 72.0;
    let longest_pt = clamped.w.max(clamped.h);
    if longest_pt * scale > max_dim as f32 {
        scale = (max_dim as f32) / longest_pt;
    }
    let width_px = ((clamped.w * scale).round() as u32).clamp(1, max_dim);
    let height_px = ((clamped.h * scale).round() as u32).clamp(1, max_dim);

    let rendered = pdf_engine.render_tile(
        orig_idx,
        width_px,
        height_px,
        scale,
        -clamped.x * scale,
        -clamped.y * scale,
    )?;

    let mut pixmap = tiny_skia::Pixmap::new(rendered.width, rendered.height)
        .ok_or_else(|| "failed to allocate image pixmap".to_string())?;
    // RenderedImage is opaque RGBA (alpha=255), so premultiplied == unpremultiplied
    let needed = (rendered.width as usize) * (rendered.height as usize) * 4;
    if rendered.rgba.len() < needed {
        return Err("rendered tile buffer smaller than expected".to_string());
    }
    pixmap.data_mut().copy_from_slice(&rendered.rgba[..needed]);
    let png_bytes = pixmap
        .encode_png()
        .map_err(|e| format!("PNG encode failed: {e}"))?;

    Ok(json!({
        "page": page_num,
        "image_id": matched_id,
        "caption": matched_caption,
        "rect": rect_json(clamped),
        "width_px": rendered.width,
        "height_px": rendered.height,
        "mime_type": "image/png",
        "data_base64": encode_base64(&png_bytes),
    }))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

struct ReconstructedLine {
    text: String,
    rect: Rect,
}

fn reconstruct_ocr_lines(words: &[OcrWord]) -> Vec<ReconstructedLine> {
    if words.is_empty() {
        return Vec::new();
    }

    let mut sorted: Vec<&OcrWord> = words.iter().collect();
    sorted.sort_by(|a, b| {
        let ra = (a.rect.center().y / 6.0).round() as i32;
        let rb = (b.rect.center().y / 6.0).round() as i32;
        ra.cmp(&rb)
            .then_with(|| a.rect.x.total_cmp(&b.rect.x))
            .then_with(|| a.rect.y.total_cmp(&b.rect.y))
    });

    let mut lines: Vec<ReconstructedLine> = Vec::new();
    for w in sorted {
        if w.text.trim().is_empty() {
            continue;
        }
        if let Some(last) = lines.last_mut() {
            let same_row = (w.rect.center().y - last.rect.center().y).abs() <= 7.0;
            if same_row {
                let gap = w.rect.x - last.rect.right();
                if gap > 36.0 {
                    last.text.push_str("  ");
                } else {
                    last.text.push(' ');
                }
                last.text.push_str(w.text.trim());
                last.rect = last.rect.union(&w.rect);
                continue;
            }
        }
        lines.push(ReconstructedLine {
            text: w.text.trim().to_string(),
            rect: w.rect,
        });
    }
    lines
}

fn snippet_around(text: &str, query_low: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let text_low = text.to_ascii_lowercase();
    let byte_pos = text_low.find(query_low).unwrap_or(0);
    let char_pos = text_low[..byte_pos].chars().count();
    let q_chars = query_low.chars().count();
    let half = max_chars.saturating_sub(q_chars) / 2;
    let start = char_pos.saturating_sub(half);
    let end = (start + max_chars).min(char_count);
    let start = end.saturating_sub(max_chars);

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    for ch in text.chars().skip(start).take(end - start) {
        out.push(ch);
    }
    if end < char_count {
        out.push('…');
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn checked_page_index(page_num: usize, page_count: usize) -> Result<usize, String> {
    if page_num == 0 || page_num > page_count {
        return Err(format!(
            "page {page_num} out of range (document has {page_count} pages, 1-indexed)"
        ));
    }
    Ok(page_num - 1)
}

fn get_required_usize(args: &Value, key: &str) -> Result<usize, String> {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .ok_or_else(|| format!("missing required integer argument: {key}"))
}

fn opt_f32(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f32> {
    obj.get(key).and_then(|v| v.as_f64()).map(|v| v as f32)
}

fn req_f32(obj: &serde_json::Map<String, Value>, key: &str, idx: usize) -> Result<f32, String> {
    obj.get(key)
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .ok_or_else(|| format!("shapes[{idx}] missing required number argument: {key}"))
}

fn parse_rect(obj: &serde_json::Map<String, Value>, idx: usize) -> Result<Rect, String> {
    if let Some(r) = obj.get("rect").and_then(|v| v.as_object()) {
        let x = req_f32(r, "x", idx)?;
        let y = req_f32(r, "y", idx)?;
        let w = req_f32(r, "w", idx)?;
        let h = req_f32(r, "h", idx)?;
        return Ok(Rect::new(x, y, w, h));
    }
    let x = req_f32(obj, "x", idx)?;
    let y = req_f32(obj, "y", idx)?;
    let w = opt_f32(obj, "w")
        .or_else(|| opt_f32(obj, "width"))
        .ok_or_else(|| format!("shapes[{idx}] missing required number argument: w"))?;
    let h = opt_f32(obj, "h")
        .or_else(|| opt_f32(obj, "height"))
        .ok_or_else(|| format!("shapes[{idx}] missing required number argument: h"))?;
    Ok(Rect::new(x, y, w, h))
}

fn parse_color(v: &Value) -> Result<[u8; 4], String> {
    match v {
        Value::Array(arr) if arr.len() == 3 || arr.len() == 4 => {
            let mut out = [0u8, 0, 0, 255];
            for (i, elem) in arr.iter().enumerate() {
                let n = elem
                    .as_u64()
                    .ok_or_else(|| "color array elements must be 0..=255 integers".to_string())?;
                if n > 255 {
                    return Err("color array elements must be 0..=255".to_string());
                }
                out[i] = n as u8;
            }
            Ok(out)
        }
        Value::String(s) => {
            let hex = s.trim().trim_start_matches('#');
            match hex.len() {
                6 => {
                    let r = u8::from_str_radix(&hex[0..2], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    let g = u8::from_str_radix(&hex[2..4], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    let b = u8::from_str_radix(&hex[4..6], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    Ok([r, g, b, 255])
                }
                8 => {
                    let r = u8::from_str_radix(&hex[0..2], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    let g = u8::from_str_radix(&hex[2..4], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    let b = u8::from_str_radix(&hex[4..6], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    let a = u8::from_str_radix(&hex[6..8], 16)
                        .map_err(|_| format!("invalid hex color '{s}'"))?;
                    Ok([r, g, b, a])
                }
                _ => Err(format!("invalid hex color '{s}' (expected #RRGGBB or #RRGGBBAA)")),
            }
        }
        _ => Err("color must be [r,g,b], [r,g,b,a], or '#RRGGBB[AA]'".to_string()),
    }
}

fn rect_json(r: Rect) -> Value {
    json!({
        "x": r.x,
        "y": r.y,
        "w": r.w,
        "h": r.h,
    })
}

fn page_kind_str(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Original { .. } => "original",
        PageKind::BlankInserted { .. } => "blank_inserted",
    }
}

fn guide_name(guide: PageGuide) -> &'static str {
    match guide {
        PageGuide::Blank => "blank",
        PageGuide::DotGrid => "dot_grid",
        PageGuide::Ruled => "ruled",
        PageGuide::Graph => "graph",
    }
}

fn shape_summary_json(s: &Shape) -> Value {
    let mut obj = json!({
        "id": s.id,
        "bbox": rect_json(s.bounding_box()),
        "proposed": s.proposed,
    });
    match &s.kind {
        ShapeKind::Line { .. } => {
            obj["kind"] = json!("line");
        }
        ShapeKind::Arrow {
            from_id,
            to_id,
            label,
            ..
        } => {
            obj["kind"] = json!("arrow");
            if let Some(fid) = from_id {
                obj["from_id"] = json!(fid);
            }
            if let Some(tid) = to_id {
                obj["to_id"] = json!(tid);
            }
            if let Some(lbl) = label {
                obj["label"] = json!(lbl);
            }
        }
        ShapeKind::Rectangle { label, rounded, .. } => {
            obj["kind"] = json!("rectangle");
            obj["rounded"] = json!(rounded);
            if let Some(lbl) = label {
                obj["label"] = json!(lbl);
            }
        }
        ShapeKind::Ellipse { label, .. } => {
            obj["kind"] = json!("ellipse");
            if let Some(lbl) = label {
                obj["label"] = json!(lbl);
            }
        }
        ShapeKind::CoordinateAxes {
            x_min,
            x_max,
            y_min,
            y_max,
            ..
        } => {
            obj["kind"] = json!("coordinate_axes");
            obj["range"] = json!([x_min, x_max, y_min, y_max]);
        }
        ShapeKind::Highlight { .. } => {
            obj["kind"] = json!("highlight");
        }
        ShapeKind::Polygon { points, closed, .. } => {
            obj["kind"] = json!(if points.len() == 3 { "triangle" } else { "polygon" });
            obj["vertex_count"] = json!(points.len());
            obj["closed"] = json!(closed);
        }
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DigitalPageObjects, PageScanResult, RenderedImage};
    use crate::model::{FieldSource, FillableField};
    use std::path::PathBuf;

    struct MockPdfEngine;
    impl PdfEngine for MockPdfEngine {
        fn page_count(&self) -> usize {
            2
        }
        fn page_size(&self, orig_page_index: usize) -> Option<(f32, f32)> {
            match orig_page_index {
                0 => Some((612.0, 792.0)),
                1 => Some((595.0, 842.0)),
                _ => None,
            }
        }
        fn render_page(&self, _orig_page_index: usize, dpi: f32) -> Result<RenderedImage, String> {
            Ok(RenderedImage {
                width: 4,
                height: 4,
                dpi,
                rgba: vec![255; 64],
            })
        }
        fn render_tile(
            &self,
            orig_page_index: usize,
            _width_px: u32,
            _height_px: u32,
            scale: f32,
            _offset_x: f32,
            _offset_y: f32,
        ) -> Result<RenderedImage, String> {
            self.render_page(orig_page_index, scale * 72.0)
        }
        fn extract_digital(&self, _orig_page_index: usize) -> Result<DigitalPageObjects, String> {
            Ok(DigitalPageObjects::default())
        }
    }

    struct MockOcrBackend;
    impl OcrBackend for MockOcrBackend {
        fn scan_page(
            &self,
            page_index: usize,
            _page_w: f32,
            _page_h: f32,
            _digital: Option<&DigitalPageObjects>,
            _rendered: Option<&RenderedImage>,
        ) -> PageScanResult {
            let mut f = FillableField::new(
                page_index,
                Rect::new(100.0, 120.0, 180.0, 18.0),
                FieldType::SingleLineText,
                FieldSource::DetectedOcr,
            );
            f.label = Some("Detected".to_string());
            PageScanResult {
                page_index,
                ocr_words: vec![OcrWord {
                    text: "ScannedHeading".to_string(),
                    rect: Rect::new(40.0, 40.0, 100.0, 14.0),
                    confidence: 95.0,
                    font_size: Some(12.0),
                    font_name: None,
                }],
                fields: vec![f],
                detected_images: Vec::new(),
                is_scanned_image_page: true,
            }
        }
    }

    fn make_test_doc(policy: McpPolicy) -> Document {
        let mut p1 = PageState::new_original(0, 612.0, 792.0);
        p1.scanned = true;
        p1.ocr_words = vec![
            OcrWord {
                text: "Tax".to_string(),
                rect: Rect::new(50.0, 40.0, 30.0, 14.0),
                confidence: 99.0,
                font_size: Some(14.0),
                font_name: None,
            },
            OcrWord {
                text: "Return".to_string(),
                rect: Rect::new(84.0, 40.0, 50.0, 14.0),
                confidence: 99.0,
                font_size: Some(14.0),
                font_name: None,
            },
            OcrWord {
                text: "Full".to_string(),
                rect: Rect::new(50.0, 100.0, 24.0, 12.0),
                confidence: 98.0,
                font_size: Some(11.0),
                font_name: None,
            },
            OcrWord {
                text: "Name:".to_string(),
                rect: Rect::new(78.0, 100.0, 36.0, 12.0),
                confidence: 98.0,
                font_size: Some(11.0),
                font_name: None,
            },
        ];
        let mut f1 = FillableField::new(
            0,
            Rect::new(120.0, 96.0, 200.0, 18.0),
            FieldType::SingleLineText,
            FieldSource::DetectedDigital,
        );
        f1.label = Some("Full Name:".to_string());
        f1.prompt = Some("Legal taxpayer name".to_string());
        f1.value = "Ada Lovelace".to_string();

        let mut f2 = FillableField::new(
            0,
            Rect::new(120.0, 140.0, 14.0, 14.0),
            FieldType::Checkbox,
            FieldSource::DetectedDigital,
        );
        f2.label = Some("Married".to_string());

        p1.fields = vec![f1, f2];

        let p2 = PageState::new_original(1, 595.0, 842.0);
        let mut doc = Document::new(
            PathBuf::from("/tmp/sample_form.pdf"),
            PathBuf::from("/tmp/.covalence/sample_form.pdf.orig.pdf"),
            PathBuf::from("/tmp/.covalence/sample_form.pdf.cov"),
            vec![p1, p2],
            [0u8; 32],
        );
        doc.mcp_policy = policy;
        doc
    }

    #[test]
    fn tool_definitions_cover_all_seven_tools() {
        let defs = tool_definitions_json();
        let arr = defs.as_array().expect("tool definitions should be array");
        let names: Vec<&str> = arr
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(names.len(), 8);
        for expected in [
            "get_document_overview",
            "get_page_context",
            "get_page_image",
            "search_document",
            "propose_fills",
            "propose_shapes",
            "insert_blank_page",
            "trigger_scan",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
    }

    #[test]
    fn mcp_policy_never_denies_all_tools() {
        let mut doc = make_test_doc(McpPolicy::Never);
        let err = execute_tool_on_doc(&mut doc, None, None, "get_document_overview", &json!({}))
            .unwrap_err();
        assert!(err.contains(":mcp this_document"));
        assert!(err.contains(":mcp always"));

        let err2 = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 0 }),
        )
        .unwrap_err();
        assert!(err2.contains("policy: never"));
        assert_eq!(doc.pages.len(), 2);
    }

    #[test]
    fn get_document_overview_and_page_context() {
        let mut doc = make_test_doc(McpPolicy::ThisDocument);
        let ov = execute_tool_on_doc(&mut doc, None, None, "get_document_overview", &json!({}))
            .unwrap();
        assert_eq!(ov["file_name"], "sample_form.pdf");
        assert_eq!(ov["page_count"], 2);
        assert_eq!(ov["scanned_pages"], 1);
        assert_eq!(ov["total_fields"], 2);
        assert_eq!(ov["filled_fields"], 1);
        assert_eq!(ov["empty_fields"], 1);
        assert_eq!(ov["pending_proposals"], 0);
        assert_eq!(ov["pages"][0]["first_heading"], "Tax Return");
        assert_eq!(ov["pages"][1]["first_heading"], Value::Null);

        let ctx = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "get_page_context",
            &json!({ "page": 1 }),
        )
        .unwrap();
        assert_eq!(ctx["page"], 1);
        assert_eq!(ctx["ocr_lines"], json!(["Tax Return", "Full Name:"]));
        assert_eq!(ctx["fields"].as_array().unwrap().len(), 2);
        assert_eq!(ctx["fields"][0]["value"], "Ada Lovelace");
        assert_eq!(ctx["fields"][1]["checked"], false);

        assert!(execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "get_page_context",
            &json!({ "page": 0 }),
        )
        .is_err());
        assert!(execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "get_page_context",
            &json!({ "page": 3 }),
        )
        .is_err());
    }

    #[test]
    fn search_document_case_insensitive_across_ocr_and_fields() {
        let mut doc = make_test_doc(McpPolicy::Always);
        let res = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "search_document",
            &json!({ "query": "tax" }),
        )
        .unwrap();
        assert!(res["total_matches"].as_u64().unwrap() >= 2);

        let limited = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "search_document",
            &json!({ "query": "tax", "max_results": 1 }),
        )
        .unwrap();
        assert_eq!(limited["matches"].as_array().unwrap().len(), 1);
        assert_eq!(limited["truncated"], true);

        let val_hit = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "search_document",
            &json!({ "query": "lovelace" }),
        )
        .unwrap();
        assert_eq!(val_hit["matches"][0]["matched_in"], "value");
        assert_eq!(val_hit["matches"][0]["page"], 1);
    }

    #[test]
    fn propose_fills_never_mutates_user_values_and_reports_unknown_ids() {
        let mut doc = make_test_doc(McpPolicy::ThisDocument);
        let f1_id = doc.pages[0].fields[0].id.0.clone();
        let f2_id = doc.pages[0].fields[1].id.0.clone();

        let res = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "propose_fills",
            &json!({
                "fills": [
                    { "field_id": f1_id, "value": "Grace Hopper", "rationale": "Updated" },
                    { "field_id": f2_id, "checked": true },
                    { "field_id": "p99_line_deadbeef", "value": "nope" }
                ]
            }),
        )
        .unwrap();

        assert_eq!(res["proposed"], 2);
        assert_eq!(res["unknown_field_ids"], json!(["p99_line_deadbeef"]));
        // Existing user-authored values MUST remain untouched.
        assert_eq!(doc.pages[0].fields[0].value, "Ada Lovelace");
        assert!(!doc.pages[0].fields[1].checked);
        assert_eq!(doc.pending_proposal_count(), 2);

        let ctx = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "get_page_context",
            &json!({ "page": 1 }),
        )
        .unwrap();
        assert_eq!(ctx["fields"][0]["proposal"]["value"], "Grace Hopper");
        assert_eq!(ctx["fields"][1]["proposal"]["checked"], true);
    }

    #[test]
    fn propose_shapes_supports_connected_mind_map_and_rejects_freehand() {
        let mut doc = make_test_doc(McpPolicy::ThisDocument);

        // Freehand / scribble / stroke MUST be rejected atomically.
        for bad_kind in ["freehand", "scribble", "stroke", "pen", "ink"] {
            let err = execute_tool_on_doc(
                &mut doc,
                None,
                None,
                "propose_shapes",
                &json!({
                    "shapes": [
                        { "page": 1, "kind": "box", "id": "should_not_exist", "x": 10, "y": 10, "w": 50, "h": 30 },
                        { "page": 1, "kind": bad_kind, "x": 0, "y": 0, "w": 10, "h": 10 }
                    ]
                }),
            )
            .unwrap_err();
            assert!(err.contains("rejected"), "expected rejection for {bad_kind}: {err}");
        }
        assert!(doc.pages[0].shapes.is_empty());

        // Mind-map batch: two nodes connected by an arrow referencing from_id/to_id + ellipse + highlight + axes.
        let res = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "propose_shapes",
            &json!({
                "shapes": [
                    { "page": 1, "kind": "node", "id": "n1", "x": 100, "y": 200, "w": 100, "h": 40, "label": "Start", "rounded": true, "fill": "#dbeafe" },
                    { "page": 1, "kind": "box", "id": "n2", "x": 300, "y": 200, "w": 100, "h": 40, "label": "End" },
                    { "page": 1, "kind": "arrow", "id": "e1", "from_id": "n1", "to_id": "n2", "label": "next" },
                    { "page": 1, "kind": "line", "id": "l1", "x1": 10, "y1": 10, "x2": 90, "y2": 10 },
                    { "page": 1, "kind": "ellipse", "id": "el1", "x": 100, "y": 300, "w": 80, "h": 50, "label": "Loop" },
                    { "page": 1, "kind": "highlight", "id": "h1", "rect": { "x": 50, "y": 95, "w": 200, "h": 20 } },
                    { "page": 1, "kind": "axes", "id": "ax1", "x": 300, "y": 300, "w": 150, "h": 150, "x_min": -4, "x_max": 4, "y_min": -4, "y_max": 4 }
                ]
            }),
        )
        .unwrap();

        assert_eq!(res["proposed"], 7);
        assert_eq!(doc.pages[0].shapes.len(), 7);
        assert!(doc.pages[0].shapes.iter().all(|s| s.proposed));

        // Verify arrow endpoints were resolved to node perimeters (n1 right edge x=200 -> n2 left edge x=300).
        let arrow = doc.pages[0].shapes.iter().find(|s| s.id == "e1").unwrap();
        match &arrow.kind {
            ShapeKind::Arrow {
                x1,
                y1,
                x2,
                y2,
                from_id,
                to_id,
                label,
            } => {
                assert_eq!(from_id.as_deref(), Some("n1"));
                assert_eq!(to_id.as_deref(), Some("n2"));
                assert_eq!(label.as_deref(), Some("next"));
                assert!((*x1 - 200.0).abs() < 0.01);
                assert!((*y1 - 220.0).abs() < 0.01);
                assert!((*x2 - 300.0).abs() < 0.01);
                assert!((*y2 - 220.0).abs() < 0.01);
            }
            other => panic!("expected arrow, got {other:?}"),
        }

        // Cross-call arrow connecting to an existing node works via get_page_context discovery.
        let ctx = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "get_page_context",
            &json!({ "page": 1 }),
        )
        .unwrap();
        assert_eq!(ctx["shapes"].as_array().unwrap().len(), 7);
        let res2 = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "propose_shapes",
            &json!({
                "shapes": [
                    { "page": 1, "kind": "arrow", "id": "e2", "from_id": "n2", "to_id": "el1" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res2["proposed"], 1);
    }

    #[test]
    fn insert_blank_page_defaults_and_custom_dimensions() {
        let mut doc = make_test_doc(McpPolicy::ThisDocument);

        // Insert before page 1 (after_page = 0) inheriting page 1 dimensions (612x792)
        let r0 = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 0, "guide": "dot_grid" }),
        )
        .unwrap();
        assert_eq!(r0["page"], 1);
        assert_eq!(r0["width"], 612.0);
        assert_eq!(r0["height"], 792.0);
        assert_eq!(r0["guide"], "dot_grid");

        // Insert at end with explicit custom size
        let r_end = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 3, "width": 500.0, "height": 700.0, "guide": "graph" }),
        )
        .unwrap();
        assert_eq!(r_end["page"], 4);
        assert_eq!(r_end["width"], 500.0);
        assert_eq!(r_end["height"], 700.0);
        assert_eq!(doc.pages.len(), 4);

        assert!(execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 99 }),
        )
        .is_err());
        assert!(execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 1, "guide": "hex" }),
        )
        .is_err());
    }

    #[test]
    fn trigger_scan_scans_unscanned_and_preserves_manual_edits() {
        let mut doc = make_test_doc(McpPolicy::ThisDocument);
        let manual = FillableField::new(
            1,
            Rect::new(20.0, 20.0, 100.0, 18.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        doc.pages[1].fields.push(manual.clone());

        let pdf = MockPdfEngine;
        let ocr = MockOcrBackend;

        // Omit page -> scans only unscanned page 2 (index 1).
        let res = execute_tool_on_doc(
            &mut doc,
            Some(&pdf),
            Some(&ocr),
            "trigger_scan",
            &json!({}),
        )
        .unwrap();
        assert_eq!(res["scanned_count"], 1);
        assert_eq!(res["pages"][0]["page"], 2);
        assert!(doc.pages[1].scanned);
        assert!(doc.pages[1].fields.iter().any(|f| f.id == manual.id));
        assert!(doc.pages[1].fields.len() >= 2);

        // Missing backends return clear error.
        assert!(execute_tool_on_doc(&mut doc, None, None, "trigger_scan", &json!({})).is_err());

        // Blank page is skipped cleanly.
        doc.insert_blank_page(2, None, None, PageGuide::Blank);
        let res_blank = execute_tool_on_doc(
            &mut doc,
            Some(&pdf),
            Some(&ocr),
            "trigger_scan",
            &json!({ "page": 3 }),
        )
        .unwrap();
        assert_eq!(res_blank["scanned_count"], 0);
        assert_eq!(res_blank["skipped_blank_pages"], json!([3]));
    }
}
