use serde_json::{json, Value};

use crate::app::config::AskConfig;
use crate::model::{Document, ProposedFill, Shape};

#[derive(Debug, Clone)]
pub struct AskResult {
    pub assistant_message: String,
    pub proposed_fills: Vec<ProposedFill>,
    pub proposed_shapes: Vec<Shape>,
    pub inserted_pages: Vec<(usize, Option<f32>, Option<f32>, String)>,
}

/// Parses a page-range specification for `:ask <pages> <prompt>`, e.g.:
/// `1`, `1-3`, `1,3,5`, `all`, or `.` (current page).
pub fn parse_page_spec(spec: &str, current_page_0: usize, total_pages: usize) -> Vec<usize> {
    if total_pages == 0 {
        return Vec::new();
    }
    let trimmed = spec.trim();
    if trimmed == "all" || trimmed == "*" {
        return (0..total_pages).collect();
    }
    if trimmed == "." {
        return vec![current_page_0.min(total_pages - 1)];
    }
    let mut pages = Vec::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(s), Ok(e)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                let lo = s.max(1).min(total_pages);
                let hi = e.max(lo).min(total_pages);
                for n in lo..=hi {
                    if !pages.contains(&(n - 1)) {
                        pages.push(n - 1);
                    }
                }
            }
        } else if let Ok(n) = p.parse::<usize>() {
            if n >= 1 && n <= total_pages && !pages.contains(&(n - 1)) {
                pages.push(n - 1);
            }
        }
    }
    if pages.is_empty() {
        pages.push(current_page_0.min(total_pages - 1));
    }
    pages
}

/// Builds a compact context payload for the selected pages to send to an OpenAI-compatible
/// `/v1/chat/completions` endpoint using the same tool schema as Covalence's MCP layer (Spec §9).
pub fn build_ask_request_body(
    doc: &Document,
    pages: &[usize],
    prompt: &str,
    model: &str,
) -> Value {
    let mut page_contexts = Vec::new();
    for &pidx in pages {
        if let Some(pg) = doc.pages.get(pidx) {
            let text: String = pg
                .ocr_words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let fields: Vec<Value> = pg
                .active_fields()
                .into_iter()
                .map(|f| {
                    json!({
                        "field_id": f.id.0,
                        "type": f.field_type,
                        "label": f.label,
                        "prompt": f.prompt,
                        "value": f.value,
                        "checked": f.checked,
                    })
                })
                .collect();
            page_contexts.push(json!({
                "page": pidx + 1,
                "width_pt": pg.total_width(),
                "height_pt": pg.total_height(),
                "text": text,
                "fields": fields,
            }));
        }
    }

    let tools = json!([
        {
            "type": "function",
            "function": {
                "name": "propose_fills",
                "description": "Propose text or checkbox fills for specific Fillable Field IDs.",
                "parameters": {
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
                                    "rationale": { "type": "string" }
                                },
                                "required": ["field_id"]
                            }
                        }
                    },
                    "required": ["fills"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "propose_shapes",
                "description": "Propose structured vector diagram shapes (box/node, arrow, ellipse, line, axes, highlight).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "shapes": {
                            "type": "array",
                            "items": { "type": "object" }
                        }
                    },
                    "required": ["shapes"]
                }
            }
        }
    ]);

    json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": "You assist the user inside Covalence PDF editor. Use propose_fills or propose_shapes tool calls to suggest reviewable answers or structured diagrams."
            },
            {
                "role": "user",
                "content": format!("Context:\n{}\n\nRequest: {}", serde_json::to_string(&page_contexts).unwrap_or_default(), prompt)
            }
        ],
        "tools": tools,
        "tool_choice": "auto"
    })
}

/// Executes `:ask <pages> <prompt>` synchronously against the configured OpenAI-compatible endpoint.
/// Intended to be invoked on a background thread so the Wayland UI never stalls.
pub fn run_ask_command(
    ask_cfg: &AskConfig,
    doc: &Document,
    pages: &[usize],
    prompt: &str,
) -> Result<AskResult, String> {
    if ask_cfg.endpoint_url.trim().is_empty() {
        return Err(
            "no :ask endpoint configured (set [ask].endpoint_url in config.toml)".to_string(),
        );
    }

    let body = build_ask_request_body(doc, pages, prompt, &ask_cfg.model);
    let mut req = ureq::post(ask_cfg.endpoint_url.trim()).set("Content-Type", "application/json");
    if !ask_cfg.api_key_env.is_empty() {
        if let Ok(key) = std::env::var(&ask_cfg.api_key_env) {
            if !key.trim().is_empty() {
                req = req.set("Authorization", &format!("Bearer {}", key.trim()));
            }
        }
    }

    let resp = req
        .send_json(body)
        .map_err(|e| format!(":ask HTTP error: {e}"))?;
    let val: Value = resp
        .into_json()
        .map_err(|e| format!(":ask invalid JSON response: {e}"))?;

    parse_openai_response(&val, doc)
}

pub fn parse_openai_response(val: &Value, doc: &Document) -> Result<AskResult, String> {
    let msg = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .ok_or_else(|| "unexpected OpenAI-compatible response format".to_string())?;

    let assistant_message = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();

    let mut proposed_fills = Vec::new();
    let mut proposed_shapes = Vec::new();
    let inserted_pages = Vec::new();

    if let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        // Reuse the exact same MCP tool layer on a temporary clone of the document (Spec §9)
        let mut scratch = Document::new(
            doc.pdf_path.clone(),
            doc.orig_backup_path.clone(),
            doc.sidecar_path.clone(),
            doc.pages.clone(),
            doc.orig_sha256,
        );
        scratch.mcp_policy = crate::model::McpPolicy::ThisDocument;
        for pg in &mut scratch.pages {
            pg.shapes.retain(|s| !s.proposed);
        }

        for tc in tool_calls {
            let fname = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if !matches!(fname, "propose_fills" | "propose_shapes") {
                continue;
            }
            let args_raw = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|a| a.as_str())
                .unwrap_or("{}");
            let args: Value = serde_json::from_str(args_raw).unwrap_or(Value::Null);
            let _ = crate::mcp::execute_tool_on_doc(&mut scratch, None, None, fname, &args);
        }

        proposed_fills.extend(scratch.proposals.into_iter().map(|mut pf| {
            if pf.agent.is_none() {
                pf.agent = Some("ask".to_string());
            }
            pf
        }));
        for pg in scratch.pages {
            for sh in pg.shapes {
                if sh.proposed {
                    proposed_shapes.push(sh);
                }
            }
        }
    }

    Ok(AskResult {
        assistant_message,
        proposed_fills,
        proposed_shapes,
        inserted_pages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FieldSource, FieldType, FillableField, PageState, Rect};
    use std::path::PathBuf;

    #[test]
    fn parses_page_specs_and_openai_tool_calls() {
        assert_eq!(parse_page_spec("1-3", 0, 5), vec![0, 1, 2]);
        assert_eq!(parse_page_spec("2,4", 0, 5), vec![1, 3]);
        assert_eq!(parse_page_spec(".", 2, 5), vec![2]);
        assert_eq!(parse_page_spec("all", 0, 3), vec![0, 1, 2]);

        let mut pg = PageState::new_original(0, 595.0, 842.0);
        let f = FillableField::new(
            0,
            Rect::new(50.0, 100.0, 200.0, 20.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        let fid = f.id.clone();
        pg.fields.push(f);
        let doc = Document::new(
            PathBuf::from("a.pdf"),
            PathBuf::from("a.orig.pdf"),
            PathBuf::from("a.cov"),
            vec![pg],
            [0; 32],
        );

        let fake_resp = json!({
            "choices": [{
                "message": {
                    "content": "Proposed an answer and a diagram node.",
                    "tool_calls": [
                        {
                            "function": {
                                "name": "propose_fills",
                                "arguments": json!({"fills": [{"field_id": fid.0, "value": "20 m/s"}]}).to_string()
                            }
                        },
                        {
                            "function": {
                                "name": "propose_shapes",
                                "arguments": json!({"shapes": [{"kind": "box", "id": "n1", "page": 1, "x": 100, "y": 200, "w": 120, "h": 40, "label": "Force"}]}).to_string()
                            }
                        }
                    ]
                }
            }]
        });

        let parsed = parse_openai_response(&fake_resp, &doc).unwrap();
        assert_eq!(parsed.proposed_fills.len(), 1);
        assert_eq!(parsed.proposed_fills[0].value, "20 m/s");
        assert_eq!(parsed.proposed_shapes.len(), 1);
        assert!(parsed.proposed_shapes[0].proposed);
    }
}
