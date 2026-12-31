use std::collections::{HashMap, HashSet};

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
                        "enum": ["blank", "dot_grid", "ruled", "graph", "cornell", "hex_grid", "isometric", "millimeter"],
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
    let mut top_words_scratch: Vec<&OcrWord> = Vec::new();

    for (idx, page) in doc.pages.iter().enumerate() {
        if page.scanned {
            scanned_pages += 1;
        }
        let mut page_total = 0_usize;
        let mut page_filled = 0_usize;
        for f in &page.fields {
            if !f.deleted {
                page_total += 1;
                if !f.is_empty() {
                    page_filled += 1;
                }
            }
        }
        total_fields += page_total;
        filled_fields += page_filled;

        let first_heading = extract_first_heading(&page.ocr_words, &mut top_words_scratch);

        let mut entry = serde_json::Map::new();
        entry.insert("page".to_string(), Value::from(idx + 1));
        entry.insert("kind".to_string(), Value::from(page_kind_str(page.kind)));
        entry.insert("width".to_string(), f32_val(page.base_width));
        entry.insert("height".to_string(), f32_val(page.base_height));
        entry.insert("scanned".to_string(), Value::Bool(page.scanned));
        entry.insert("field_count".to_string(), Value::from(page_total));
        entry.insert("filled_count".to_string(), Value::from(page_filled));
        entry.insert(
            "image_count".to_string(),
            Value::from(page.detected_images.len()),
        );
        entry.insert("first_heading".to_string(), opt_str_val(first_heading));
        if let PageKind::BlankInserted { guide } = page.kind {
            entry.insert("guide".to_string(), Value::from(guide_name(guide)));
        }
        pages_summary.push(Value::Object(entry));
    }

    let mut out = serde_json::Map::new();
    out.insert("file_name".to_string(), Value::String(file_name));
    out.insert("page_count".to_string(), Value::from(doc.pages.len()));
    out.insert("scanned_pages".to_string(), Value::from(scanned_pages));
    out.insert("total_fields".to_string(), Value::from(total_fields));
    out.insert("filled_fields".to_string(), Value::from(filled_fields));
    out.insert(
        "empty_fields".to_string(),
        Value::from(total_fields.saturating_sub(filled_fields)),
    );
    out.insert(
        "pending_proposals".to_string(),
        Value::from(doc.pending_proposal_count()),
    );
    out.insert("mcp_policy".to_string(), Value::from(doc.mcp_policy.as_str()));
    out.insert("pages".to_string(), Value::Array(pages_summary));
    Ok(Value::Object(out))
}

fn tool_get_page_context(doc: &Document, args: &Value) -> Result<Value, String> {
    let page_num = get_required_usize(args, "page")?;
    let page_idx = checked_page_index(page_num, doc.pages.len())?;
    let page = &doc.pages[page_idx];

    let ocr_lines: Vec<Value> = reconstruct_ocr_lines(&page.ocr_words)
        .into_iter()
        .map(|l| Value::String(l.text))
        .collect();

    let proposals_by_field: HashMap<&str, &ProposedFill> = if doc.proposals.is_empty() {
        HashMap::new()
    } else {
        let mut map = HashMap::with_capacity(doc.proposals.len());
        for p in &doc.proposals {
            map.entry(p.field_id.0.as_str()).or_insert(p);
        }
        map
    };

    let fields: Vec<Value> = page
        .active_fields()
        .into_iter()
        .map(|f| {
            let proposal = match proposals_by_field.get(f.id.0.as_str()) {
                Some(p) => {
                    let mut pm = serde_json::Map::new();
                    pm.insert("id".to_string(), Value::String(p.id.clone()));
                    pm.insert("value".to_string(), Value::String(p.value.clone()));
                    pm.insert(
                        "checked".to_string(),
                        p.checked.map(Value::Bool).unwrap_or(Value::Null),
                    );
                    pm.insert("rationale".to_string(), opt_str_val(p.rationale.clone()));
                    Value::Object(pm)
                }
                None => Value::Null,
            };
            let mut obj = serde_json::Map::new();
            obj.insert("id".to_string(), Value::String(f.id.0.clone()));
            obj.insert(
                "type".to_string(),
                serde_json::to_value(f.field_type).unwrap_or(Value::Null),
            );
            obj.insert("rect".to_string(), rect_json(f.rect));
            obj.insert("label".to_string(), opt_str_val(f.label.clone()));
            obj.insert("prompt".to_string(), opt_str_val(f.prompt.clone()));
            obj.insert("is_empty".to_string(), Value::Bool(f.is_empty()));
            obj.insert("proposal".to_string(), proposal);
            if f.field_type == FieldType::Checkbox {
                obj.insert("checked".to_string(), Value::Bool(f.checked));
            } else {
                obj.insert("value".to_string(), Value::String(f.value.clone()));
            }
            Value::Object(obj)
        })
        .collect();

    let shapes: Vec<Value> = page.shapes.iter().map(shape_summary_json).collect();
    let images: Vec<Value> = page
        .detected_images
        .iter()
        .map(|img| {
            let mut im = serde_json::Map::new();
            im.insert("id".to_string(), Value::String(img.id.clone()));
            im.insert("rect".to_string(), rect_json(img.rect));
            im.insert("pixel_width".to_string(), Value::from(img.pixel_width));
            im.insert("pixel_height".to_string(), Value::from(img.pixel_height));
            im.insert("caption".to_string(), opt_str_val(img.caption.clone()));
            im.insert(
                "is_full_page_scan".to_string(),
                Value::Bool(img.is_full_page_scan),
            );
            Value::Object(im)
        })
        .collect();

    let mut margins = serde_json::Map::new();
    margins.insert("top".to_string(), f32_val(page.margins.top));
    margins.insert("right".to_string(), f32_val(page.margins.right));
    margins.insert("bottom".to_string(), f32_val(page.margins.bottom));
    margins.insert("left".to_string(), f32_val(page.margins.left));

    let mut result = serde_json::Map::new();
    result.insert("page".to_string(), Value::from(page_num));
    result.insert("kind".to_string(), Value::from(page_kind_str(page.kind)));
    result.insert("width".to_string(), f32_val(page.base_width));
    result.insert("height".to_string(), f32_val(page.base_height));
    result.insert("total_width".to_string(), f32_val(page.total_width()));
    result.insert("total_height".to_string(), f32_val(page.total_height()));
    result.insert("margins".to_string(), Value::Object(margins));
    result.insert("scanned".to_string(), Value::Bool(page.scanned));
    result.insert("ocr_lines".to_string(), Value::Array(ocr_lines));
    result.insert("fields".to_string(), Value::Array(fields));
    result.insert("images".to_string(), Value::Array(images));
    result.insert("shapes".to_string(), Value::Array(shapes));
    if let PageKind::BlankInserted { guide } = page.kind {
        result.insert("guide".to_string(), Value::from(guide_name(guide)));
    }
    Ok(Value::Object(result))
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
    let needle = query_low.as_bytes();
    let query_chars = query_low.chars().count();
    let first_space = needle.iter().position(|&b| b == b' ');
    let has_space = first_space.is_some();
    let first_token = match first_space {
        Some(sp) => &needle[..sp],
        None => needle,
    };

    let max_results = match args.get("max_results") {
        None | Some(Value::Null) => DEFAULT_MAX_SEARCH_RESULTS,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "max_results must be a positive integer".to_string())?
            .clamp(1, HARD_MAX_SEARCH_RESULTS as u64) as usize,
    };

    let mut matches: Vec<Value> = Vec::with_capacity(max_results.min(32));
    let mut total_matches = 0_usize;
    let mut ocr_scratch: Vec<(i32, usize)> = Vec::new();
    let mut line_buf = String::new();

    for (page_idx, page) in doc.pages.iter().enumerate() {
        let page_num = page_idx + 1;

        search_page_ocr(
            &page.ocr_words,
            page_num,
            needle,
            first_token,
            has_space,
            query_chars,
            max_results,
            &mut matches,
            &mut total_matches,
            &mut ocr_scratch,
            &mut line_buf,
        );

        if page.fields.is_empty() {
            continue;
        }

        if matches.len() >= max_results {
            // Only need exact total_matches count; reading-order sort is unnecessary.
            for field in &page.fields {
                if field.deleted {
                    continue;
                }
                if let Some(ref label) = field.label {
                    if find_ascii_case_insensitive(label, needle).is_some() {
                        total_matches += 1;
                    }
                }
                if let Some(ref prompt) = field.prompt {
                    if find_ascii_case_insensitive(prompt, needle).is_some() {
                        total_matches += 1;
                    }
                }
                if !field.value.is_empty()
                    && find_ascii_case_insensitive(&field.value, needle).is_some()
                {
                    total_matches += 1;
                }
            }
            continue;
        }

        // Quick pre-check before allocating/sorting active fields in reading order.
        let any_field_match = page.fields.iter().any(|field| {
            !field.deleted
                && (field
                    .label
                    .as_deref()
                    .is_some_and(|s| find_ascii_case_insensitive(s, needle).is_some())
                    || field
                        .prompt
                        .as_deref()
                        .is_some_and(|s| find_ascii_case_insensitive(s, needle).is_some())
                    || (!field.value.is_empty()
                        && find_ascii_case_insensitive(&field.value, needle).is_some()))
        });
        if !any_field_match {
            continue;
        }

        for field in page.active_fields() {
            if let Some(ref label) = field.label {
                if let Some(pos) = find_ascii_case_insensitive(label, needle) {
                    total_matches += 1;
                    if matches.len() < max_results {
                        let mut m = serde_json::Map::new();
                        m.insert("page".to_string(), Value::from(page_num));
                        m.insert("kind".to_string(), Value::from("field"));
                        m.insert("matched_in".to_string(), Value::from("label"));
                        m.insert("field_id".to_string(), Value::String(field.id.0.clone()));
                        m.insert(
                            "snippet".to_string(),
                            Value::String(snippet_around_at(label, pos, query_chars, 120)),
                        );
                        m.insert("rect".to_string(), rect_json(field.rect));
                        matches.push(Value::Object(m));
                    }
                }
            }
            if let Some(ref prompt) = field.prompt {
                if let Some(pos) = find_ascii_case_insensitive(prompt, needle) {
                    total_matches += 1;
                    if matches.len() < max_results {
                        let mut m = serde_json::Map::new();
                        m.insert("page".to_string(), Value::from(page_num));
                        m.insert("kind".to_string(), Value::from("field"));
                        m.insert("matched_in".to_string(), Value::from("prompt"));
                        m.insert("field_id".to_string(), Value::String(field.id.0.clone()));
                        m.insert(
                            "snippet".to_string(),
                            Value::String(snippet_around_at(prompt, pos, query_chars, 120)),
                        );
                        m.insert("rect".to_string(), rect_json(field.rect));
                        matches.push(Value::Object(m));
                    }
                }
            }
            if !field.value.is_empty() {
                if let Some(pos) = find_ascii_case_insensitive(&field.value, needle) {
                    total_matches += 1;
                    if matches.len() < max_results {
                        let mut m = serde_json::Map::new();
                        m.insert("page".to_string(), Value::from(page_num));
                        m.insert("kind".to_string(), Value::from("field"));
                        m.insert("matched_in".to_string(), Value::from("value"));
                        m.insert("field_id".to_string(), Value::String(field.id.0.clone()));
                        m.insert("label".to_string(), opt_str_val(field.label.clone()));
                        m.insert(
                            "snippet".to_string(),
                            Value::String(snippet_around_at(&field.value, pos, query_chars, 120)),
                        );
                        m.insert("rect".to_string(), rect_json(field.rect));
                        matches.push(Value::Object(m));
                    }
                }
            }
        }
    }

    let truncated = total_matches > matches.len();
    let mut out = serde_json::Map::new();
    out.insert("query".to_string(), Value::from(query_trimmed));
    out.insert("total_matches".to_string(), Value::from(total_matches));
    out.insert("truncated".to_string(), Value::Bool(truncated));
    out.insert("matches".to_string(), Value::Array(matches));
    Ok(Value::Object(out))
}

fn tool_propose_fills(doc: &mut Document, args: &Value) -> Result<Value, String> {
    let fills = args
        .get("fills")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing required array argument: fills".to_string())?;

    // Resolve all field_id -> page_index in a single O(F + fills) HashMap pass (zero String clones).
    let resolved_pages: Vec<Option<usize>> = if fills.is_empty() {
        Vec::new()
    } else {
        let mut field_to_page: HashMap<&str, usize> = HashMap::new();
        for (pidx, pg) in doc.pages.iter().enumerate() {
            for f in &pg.fields {
                if !f.deleted {
                    field_to_page.entry(f.id.0.as_str()).or_insert(pidx);
                }
            }
        }
        fills
            .iter()
            .map(|item| {
                item.as_object()
                    .and_then(|obj| obj.get("field_id"))
                    .and_then(|v| v.as_str())
                    .and_then(|id| field_to_page.get(id).copied())
            })
            .collect()
    };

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

        let Some(page_index) = resolved_pages[idx] else {
            unknown_field_ids.push(field_id_str.to_string());
            continue;
        };
        let field_id = FieldId(field_id_str.to_string());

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
    // Lazily populate existing shape IDs ONLY on targeted pages that validate connectors.
    let mut parsed: Vec<Shape> = Vec::with_capacity(items.len());
    let mut existing_ids_per_page: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut batch_ids_per_page: HashMap<usize, HashSet<String>> = HashMap::new();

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
                    if !has_explicit_coords {
                        let known_existing = existing_ids_per_page
                            .entry(page_idx)
                            .or_insert_with(|| {
                                doc.pages[page_idx]
                                    .shapes
                                    .iter()
                                    .map(|s| s.id.clone())
                                    .collect()
                            });
                        let batch_ids = batch_ids_per_page.get(&page_idx);
                        let has_fid = known_existing.contains(fid.as_str())
                            || batch_ids.is_some_and(|b| b.contains(fid.as_str()));
                        if !has_fid {
                            return Err(format!(
                                "shapes[{idx}]: arrow from_id '{fid}' not found on page {page_num}"
                            ));
                        }
                        let has_tid = known_existing.contains(tid.as_str())
                            || batch_ids.is_some_and(|b| b.contains(tid.as_str()));
                        if !has_tid {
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

        batch_ids_per_page
            .entry(page_idx)
            .or_default()
            .insert(id.clone());
        parsed.push(Shape {
            id,
            page_index: page_idx,
            kind,
            stroke_color,
            stroke_width,
            stroke_style: crate::model::StrokeStyle::Solid,
            proposed: true,
            rationale,
            layer_id: 0,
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
                format!("unknown guide '{s}' (valid: blank, dot_grid, ruled, graph, cornell, hex_grid, isometric, millimeter)")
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

    // Fast path: skip 144 DPI raster rendering when digital PDF already has text and no large
    // full-page scan image, even if `scan.fields.is_empty()` (pure digital prose pages).
    let rendered = if !has_digital_text || has_large_image {
        pdf_engine.render_page(orig_idx, 144.0).ok()
    } else {
        None
    };

    let scan = ocr_backend.scan_page(
        page_idx,
        page.base_width,
        page.base_height,
        digital.as_ref(),
        rendered.as_ref(),
    );

    let word_count = scan.ocr_words.len();
    let is_scanned = scan.is_scanned_image_page;
    page.merge_scan_results_full(scan.ocr_words, scan.fields, scan.detected_images, is_scanned);

    ScanSummary {
        words: word_count,
        fields: page.fields.iter().filter(|f| !f.deleted).count(),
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

    // Zero-copy wrap: RenderedImage is opaque RGBA (alpha=255), so premultiplied == unpremultiplied.
    let needed = (rendered.width as usize)
        .checked_mul(rendered.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    let mut rgba = rendered.rgba;
    if rgba.len() < needed {
        return Err("rendered tile buffer smaller than expected".to_string());
    }
    rgba.truncate(needed);
    let size = tiny_skia::IntSize::from_wh(rendered.width, rendered.height)
        .ok_or_else(|| "failed to allocate image pixmap".to_string())?;
    let pixmap = tiny_skia::Pixmap::from_vec(rgba, size)
        .ok_or_else(|| "failed to wrap rendered image pixmap".to_string())?;
    let png_bytes = pixmap
        .encode_png()
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    drop(pixmap);
    let data_base64 = encode_base64(&png_bytes);

    let mut out = serde_json::Map::new();
    out.insert("page".to_string(), Value::from(page_num));
    out.insert("image_id".to_string(), opt_str_val(matched_id));
    out.insert("caption".to_string(), opt_str_val(matched_caption));
    out.insert("rect".to_string(), rect_json(clamped));
    out.insert("width_px".to_string(), Value::from(rendered.width));
    out.insert("height_px".to_string(), Value::from(rendered.height));
    out.insert("mime_type".to_string(), Value::from("image/png"));
    out.insert("data_base64".to_string(), Value::String(data_base64));
    Ok(Value::Object(out))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let triple = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.extend_from_slice(&[
            TABLE[((triple >> 18) & 0x3F) as usize],
            TABLE[((triple >> 12) & 0x3F) as usize],
            TABLE[((triple >> 6) & 0x3F) as usize],
            TABLE[(triple & 0x3F) as usize],
        ]);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let triple = (rem[0] as u32) << 16;
            out.extend_from_slice(&[
                TABLE[((triple >> 18) & 0x3F) as usize],
                TABLE[((triple >> 12) & 0x3F) as usize],
                b'=',
                b'=',
            ]);
        }
        2 => {
            let triple = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.extend_from_slice(&[
                TABLE[((triple >> 18) & 0x3F) as usize],
                TABLE[((triple >> 12) & 0x3F) as usize],
                TABLE[((triple >> 6) & 0x3F) as usize],
                b'=',
            ]);
        }
        _ => {}
    }
    // SAFETY: every byte pushed is from ASCII `TABLE` or `b'='`.
    unsafe { String::from_utf8_unchecked(out) }
}

#[inline]
fn ocr_row_bucket(rect: Rect) -> i32 {
    (rect.center().y / 6.0).round() as i32
}

#[inline]
fn find_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> Option<usize> {
    let h = haystack.as_bytes();
    let n_len = needle_lower.len();
    if n_len == 0 {
        return Some(0);
    }
    if n_len > h.len() {
        return None;
    }
    let first = needle_lower[0];
    if n_len == 1 {
        return h.iter().position(|&b| b.to_ascii_lowercase() == first);
    }
    let last = needle_lower[n_len - 1];
    let last_start = h.len() - n_len;
    let mut i = 0;
    while i <= last_start {
        if h[i].to_ascii_lowercase() == first
            && h[i + n_len - 1].to_ascii_lowercase() == last
            && h[i + 1..i + n_len - 1]
                .iter()
                .zip(&needle_lower[1..n_len - 1])
                .all(|(&a, &b)| a.to_ascii_lowercase() == b)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn push_capped(out: &mut String, count: &mut usize, s: &str, max_chars: usize) -> bool {
    for ch in s.chars() {
        if *count >= max_chars {
            out.push('…');
            return true;
        }
        out.push(ch);
        *count += 1;
    }
    false
}

/// Extracts only the first non-empty OCR line (up to 120 chars) without sorting or reconstructing
/// the entire page. Reuses `scratch` across pages for near-zero heap allocations.
fn extract_first_heading<'a>(
    words: &'a [OcrWord],
    scratch: &mut Vec<&'a OcrWord>,
) -> Option<String> {
    if words.is_empty() {
        return None;
    }

    // Pass 1: find the earliest non-empty word under the exact `reconstruct_ocr_lines` sort key.
    let mut first: Option<(i32, &'a OcrWord)> = None;
    for w in words {
        if w.text.trim().is_empty() {
            continue;
        }
        let ra = ocr_row_bucket(w.rect);
        match first {
            None => first = Some((ra, w)),
            Some((best_ra, best_w)) => {
                if ra < best_ra
                    || (ra == best_ra
                        && w.rect
                            .x
                            .total_cmp(&best_w.rect.x)
                            .then_with(|| w.rect.y.total_cmp(&best_w.rect.y))
                            == std::cmp::Ordering::Less)
                {
                    first = Some((ra, w));
                }
            }
        }
    }
    let (_min_ra, first_w) = first?;
    let first_cy = first_w.rect.center().y;

    // Pass 2: collect only top-line candidate words within Y tolerance into reused scratch.
    scratch.clear();
    let mut cap_est = 0usize;
    for w in words {
        if w.text.trim().is_empty() {
            continue;
        }
        let dy = (w.rect.center().y - first_cy).abs();
        if dy <= 14.0 {
            scratch.push(w);
            if dy <= 7.0 {
                cap_est += w.text.len() + 2;
            }
        }
    }

    if scratch.len() > 1 {
        scratch.sort_by(|a, b| {
            ocr_row_bucket(a.rect)
                .cmp(&ocr_row_bucket(b.rect))
                .then_with(|| a.rect.x.total_cmp(&b.rect.x))
                .then_with(|| a.rect.y.total_cmp(&b.rect.y))
        });
    }

    let mut out = String::with_capacity(cap_est.min(128));
    let mut char_count = 0usize;
    let head = scratch[0];
    let mut line_rect = head.rect;
    if push_capped(&mut out, &mut char_count, head.text.trim(), 120) {
        return Some(out);
    }
    for &w in &scratch[1..] {
        if (w.rect.center().y - line_rect.center().y).abs() > 7.0 {
            break;
        }
        let gap = w.rect.x - line_rect.right();
        let sep = if gap > 36.0 { "  " } else { " " };
        if push_capped(&mut out, &mut char_count, sep, 120) {
            break;
        }
        if push_capped(&mut out, &mut char_count, w.text.trim(), 120) {
            break;
        }
        line_rect = line_rect.union(&w.rect);
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn search_page_ocr(
    words: &[OcrWord],
    page_num: usize,
    needle: &[u8],
    first_token: &[u8],
    has_space: bool,
    query_chars: usize,
    max_results: usize,
    matches: &mut Vec<Value>,
    total_matches: &mut usize,
    scratch: &mut Vec<(i32, usize)>,
    line_buf: &mut String,
) {
    if words.is_empty() {
        return;
    }

    // Fast path: single-pass streaming scan when `words` is already in `(row_bucket, x, y)` order
    // (true for virtually all PDFium/Tesseract outputs). Zero Vec allocs and zero String allocs
    // for non-matching lines or after `matches.len() >= max_results`.
    let saved_total = *total_matches;
    let saved_matches_len = matches.len();
    let mut prev_key: Option<(i32, f32, f32)> = None;
    let mut in_line = false;
    let mut line_start = 0usize;
    let mut line_rect = Rect::new(0.0, 0.0, 0.0, 0.0);
    let mut line_has_candidate = false;
    let mut out_of_order = false;

    for (idx, w) in words.iter().enumerate() {
        let t = w.text.trim();
        if t.is_empty() {
            continue;
        }
        let ra = ocr_row_bucket(w.rect);
        if let Some((pra, px, py)) = prev_key {
            let ord = ra
                .cmp(&pra)
                .then_with(|| w.rect.x.total_cmp(&px))
                .then_with(|| w.rect.y.total_cmp(&py));
            if ord == std::cmp::Ordering::Less {
                out_of_order = true;
                break;
            }
        }
        prev_key = Some((ra, w.rect.x, w.rect.y));

        if in_line {
            if (w.rect.center().y - line_rect.center().y).abs() <= 7.0 {
                line_rect = line_rect.union(&w.rect);
                if !line_has_candidate && find_ascii_case_insensitive(t, first_token).is_some() {
                    line_has_candidate = true;
                }
                continue;
            }
            if line_has_candidate {
                finalize_ocr_line(
                    words[line_start..idx].iter(),
                    line_rect,
                    page_num,
                    needle,
                    has_space,
                    query_chars,
                    max_results,
                    matches,
                    total_matches,
                    line_buf,
                );
            }
        }

        in_line = true;
        line_start = idx;
        line_rect = w.rect;
        line_has_candidate = find_ascii_case_insensitive(t, first_token).is_some();
    }

    if !out_of_order {
        if in_line && line_has_candidate {
            finalize_ocr_line(
                words[line_start..].iter(),
                line_rect,
                page_num,
                needle,
                has_space,
                query_chars,
                max_results,
                matches,
                total_matches,
                line_buf,
            );
        }
        return;
    }

    // Fallback for unsorted words: roll back partial fast-pass results, pre-check if any word on
    // this page contains `first_token`, and only then sort in the reused `scratch` buffer.
    *total_matches = saved_total;
    matches.truncate(saved_matches_len);

    if !words.iter().any(|w| {
        let t = w.text.trim();
        !t.is_empty() && find_ascii_case_insensitive(t, first_token).is_some()
    }) {
        return;
    }

    scratch.clear();
    for (idx, w) in words.iter().enumerate() {
        if !w.text.trim().is_empty() {
            scratch.push((ocr_row_bucket(w.rect), idx));
        }
    }
    scratch.sort_by(|&(ra, ia), &(rb, ib)| {
        let a = &words[ia];
        let b = &words[ib];
        ra.cmp(&rb)
            .then_with(|| a.rect.x.total_cmp(&b.rect.x))
            .then_with(|| a.rect.y.total_cmp(&b.rect.y))
    });

    let mut line_start_pos = 0usize;
    let first_w = &words[scratch[0].1];
    let mut cur_rect = first_w.rect;
    let mut cur_candidate =
        find_ascii_case_insensitive(first_w.text.trim(), first_token).is_some();

    for pos in 1..scratch.len() {
        let w = &words[scratch[pos].1];
        if (w.rect.center().y - cur_rect.center().y).abs() <= 7.0 {
            cur_rect = cur_rect.union(&w.rect);
            if !cur_candidate
                && find_ascii_case_insensitive(w.text.trim(), first_token).is_some()
            {
                cur_candidate = true;
            }
            continue;
        }
        if cur_candidate {
            finalize_ocr_line(
                scratch[line_start_pos..pos].iter().map(|&(_, i)| &words[i]),
                cur_rect,
                page_num,
                needle,
                has_space,
                query_chars,
                max_results,
                matches,
                total_matches,
                line_buf,
            );
        }
        line_start_pos = pos;
        cur_rect = w.rect;
        cur_candidate = find_ascii_case_insensitive(w.text.trim(), first_token).is_some();
    }

    if cur_candidate {
        finalize_ocr_line(
            scratch[line_start_pos..].iter().map(|&(_, i)| &words[i]),
            cur_rect,
            page_num,
            needle,
            has_space,
            query_chars,
            max_results,
            matches,
            total_matches,
            line_buf,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_ocr_line<'a>(
    line_words: impl Iterator<Item = &'a OcrWord>,
    line_rect: Rect,
    page_num: usize,
    needle: &[u8],
    has_space: bool,
    query_chars: usize,
    max_results: usize,
    matches: &mut Vec<Value>,
    total_matches: &mut usize,
    line_buf: &mut String,
) {
    if !has_space && matches.len() >= max_results {
        *total_matches += 1;
        return;
    }

    line_buf.clear();
    let mut running_rect: Option<Rect> = None;
    for w in line_words {
        let t = w.text.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(prev) = running_rect {
            let gap = w.rect.x - prev.right();
            if gap > 36.0 {
                line_buf.push_str("  ");
            } else {
                line_buf.push(' ');
            }
            running_rect = Some(prev.union(&w.rect));
        } else {
            running_rect = Some(w.rect);
        }
        line_buf.push_str(t);
    }

    if let Some(match_pos) = find_ascii_case_insensitive(line_buf, needle) {
        *total_matches += 1;
        if matches.len() < max_results {
            let mut m = serde_json::Map::new();
            m.insert("page".to_string(), Value::from(page_num));
            m.insert("kind".to_string(), Value::from("ocr"));
            m.insert(
                "snippet".to_string(),
                Value::String(snippet_around_at(line_buf, match_pos, query_chars, 120)),
            );
            m.insert("rect".to_string(), rect_json(line_rect));
            matches.push(Value::Object(m));
        }
    }
}

struct ReconstructedLine {
    text: String,
    rect: Rect,
}

fn reconstruct_ocr_lines(words: &[OcrWord]) -> Vec<ReconstructedLine> {
    if words.is_empty() {
        return Vec::new();
    }

    let mut sorted: Vec<(i32, &OcrWord)> = words
        .iter()
        .filter(|w| !w.text.trim().is_empty())
        .map(|w| (ocr_row_bucket(w.rect), w))
        .collect();
    sorted.sort_by(|&(ra, a), &(rb, b)| {
        ra.cmp(&rb)
            .then_with(|| a.rect.x.total_cmp(&b.rect.x))
            .then_with(|| a.rect.y.total_cmp(&b.rect.y))
    });

    let mut lines: Vec<ReconstructedLine> = Vec::new();
    for (_, w) in sorted {
        let trimmed = w.text.trim();
        if let Some(last) = lines.last_mut() {
            let same_row = (w.rect.center().y - last.rect.center().y).abs() <= 7.0;
            if same_row {
                let gap = w.rect.x - last.rect.right();
                if gap > 36.0 {
                    last.text.push_str("  ");
                } else {
                    last.text.push(' ');
                }
                last.text.push_str(trimmed);
                last.rect = last.rect.union(&w.rect);
                continue;
            }
        }
        lines.push(ReconstructedLine {
            text: trimmed.to_string(),
            rect: w.rect,
        });
    }
    lines
}

fn snippet_around_at(text: &str, byte_pos: usize, q_chars: usize, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let char_pos = text[..byte_pos].chars().count();
    let half = max_chars.saturating_sub(q_chars) / 2;
    let start = char_pos.saturating_sub(half);
    let end = (start + max_chars).min(char_count);
    let start = end.saturating_sub(max_chars);

    let mut start_byte = 0usize;
    let mut end_byte = text.len();
    for (ci, (bi, _)) in text.char_indices().enumerate() {
        if ci == start {
            start_byte = bi;
        }
        if ci == end {
            end_byte = bi;
            break;
        }
    }

    let mut out = String::with_capacity((end_byte - start_byte) + 6);
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start_byte..end_byte]);
    if end < char_count {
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

#[inline]
fn opt_str_val(s: Option<String>) -> Value {
    match s {
        Some(v) => Value::String(v),
        None => Value::Null,
    }
}

#[inline]
fn f32_val(v: f32) -> Value {
    serde_json::Number::from_f64(v as f64)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn rect_json(r: Rect) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("x".to_string(), f32_val(r.x));
    m.insert("y".to_string(), f32_val(r.y));
    m.insert("w".to_string(), f32_val(r.w));
    m.insert("h".to_string(), f32_val(r.h));
    Value::Object(m)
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
        PageGuide::Cornell => "cornell",
        PageGuide::HexGrid => "hex_grid",
        PageGuide::Isometric => "isometric",
        PageGuide::Millimeter => "millimeter",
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
        let r_hex = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 1, "guide": "hex" }),
        )
        .unwrap();
        assert_eq!(r_hex["guide"], "hex_grid");
        assert!(execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "insert_blank_page",
            &json!({ "after_page": 1, "guide": "bogus_grid" }),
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

    #[test]
    fn extract_first_heading_and_search_match_unsorted_and_multiword_queries() {
        let mut doc = make_test_doc(McpPolicy::Always);
        // Reverse word order on page 1 to exercise unsorted fallback paths.
        doc.pages[0].ocr_words.reverse();

        let ov = execute_tool_on_doc(&mut doc, None, None, "get_document_overview", &json!({}))
            .unwrap();
        assert_eq!(ov["pages"][0]["first_heading"], "Tax Return");

        let multi = execute_tool_on_doc(
            &mut doc,
            None,
            None,
            "search_document",
            &json!({ "query": "tax return" }),
        )
        .unwrap();
        assert_eq!(multi["total_matches"], 1);
        assert_eq!(multi["matches"][0]["snippet"], "Tax Return");

        // Test page_image zero-copy PNG + base64 round-trip.
        let pdf = MockPdfEngine;
        let img = execute_tool_on_doc(
            &mut doc,
            Some(&pdf),
            None,
            "get_page_image",
            &json!({ "page": 1 }),
        )
        .unwrap();
        assert_eq!(img["mime_type"], "image/png");
        assert!(!img["data_base64"].as_str().unwrap().is_empty());
    }
}
