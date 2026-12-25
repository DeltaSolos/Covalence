use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::engine::{HybridOcrBackend, PdfEngine, PdfiumEngine};
use crate::mcp::ipc::{IpcCallError, IpcClient, IpcRequest};
use crate::mcp::tools::{execute_tool_on_doc, tool_definitions_json};
use crate::model::{Document, McpPolicy, PageState};
use crate::storage::{ensure_original_backup, load_sidecar, save_sidecar, DocumentPaths};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Clone)]
pub enum McpTransportMode {
    /// Attach strictly to a live GUI instance over Unix domain socket IPC.
    LiveSocket { socket_path: PathBuf },
    /// Operate directly on Original Backup + Sidecar Overlay without baking the live PDF.
    Headless {
        pdf_path: PathBuf,
        allow_headless_policy: Option<McpPolicy>,
    },
    /// Prefer live GUI socket when available; fall back to headless Sidecar Overlay mode
    /// if no live GUI is listening and `pdf_path` is provided.
    Auto {
        socket_path: PathBuf,
        pdf_path: Option<PathBuf>,
        allow_headless_policy: Option<McpPolicy>,
    },
}

/// Runs the MCP JSON-RPC 2.0 server over generic `BufRead`/`Write` streams using `mode`.
pub fn run_stdio_server<R: BufRead, W: Write>(
    reader: R,
    writer: W,
    mode: McpTransportMode,
) -> io::Result<()> {
    run_stdio_server_with_handler(reader, writer, |tool, args| {
        dispatch_tool(&mode, tool, args)
    })
}

/// Runs the MCP JSON-RPC 2.0 server over generic `BufRead`/`Write` streams with a custom tool
/// callback (100% unit-testable in-memory).
pub fn run_stdio_server_with_handler<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    mut call_tool: impl FnMut(&str, Value) -> Result<Value, String>,
) -> io::Result<()> {
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_jsonrpc_error(&mut writer, Value::Null, -32700, format!("Parse error: {e}"))?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = match msg.get("method").and_then(|v| v.as_str()) {
            Some(m) => m,
            None => {
                if let Some(id) = id {
                    write_jsonrpc_error(&mut writer, id, -32600, "Invalid Request: missing method")?;
                }
                continue;
            }
        };

        match method {
            "initialize" => {
                if let Some(id) = id {
                    let result = json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "covalence",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    });
                    write_jsonrpc_result(&mut writer, id, result)?;
                }
            }
            "notifications/initialized" | "initialized" => {
                // Notification: never emit a response.
            }
            "ping" => {
                if let Some(id) = id {
                    write_jsonrpc_result(&mut writer, id, json!({}))?;
                }
            }
            "tools/list" => {
                if let Some(id) = id {
                    let result = json!({
                        "tools": tool_definitions_json()
                    });
                    write_jsonrpc_result(&mut writer, id, result)?;
                }
            }
            "tools/call" => {
                let Some(id) = id else {
                    continue;
                };
                let params = msg.get("params").unwrap_or(&Value::Null);
                let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                    write_jsonrpc_error(
                        &mut writer,
                        id,
                        -32602,
                        "Invalid params: missing string 'name'",
                    )?;
                    continue;
                };
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let result = match call_tool(name, arguments) {
                    Ok(val) => {
                        let text = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        })
                    }
                    Err(err) => json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    }),
                };
                write_jsonrpc_result(&mut writer, id, result)?;
            }
            other => {
                if let Some(id) = id {
                    write_jsonrpc_error(
                        &mut writer,
                        id,
                        -32601,
                        format!("Method not found: {other}"),
                    )?;
                }
            }
        }
    }

    Ok(())
}

fn dispatch_tool(mode: &McpTransportMode, tool: &str, args: Value) -> Result<Value, String> {
    match mode {
        McpTransportMode::LiveSocket { socket_path } => {
            let req = IpcRequest {
                tool: tool.to_string(),
                args,
            };
            call_live_socket(socket_path, &req).map_err(IpcCallError::into_message)
        }
        McpTransportMode::Headless {
            pdf_path,
            allow_headless_policy,
        } => dispatch_headless(pdf_path, *allow_headless_policy, tool, &args),
        McpTransportMode::Auto {
            socket_path,
            pdf_path,
            allow_headless_policy,
        } => {
            let req = IpcRequest {
                tool: tool.to_string(),
                args: args.clone(),
            };
            match call_live_socket(socket_path, &req) {
                Ok(val) => Ok(val),
                // Only fall back to headless when no live GUI is listening.
                // Never bypass a live GUI's McpPolicy::Never denial or tool error.
                Err(IpcCallError::Unavailable(reason)) => {
                    if let Some(pdf_path) = pdf_path {
                        dispatch_headless(pdf_path, *allow_headless_policy, tool, &args)
                    } else {
                        Err(format!(
                            "{reason}. Start Covalence with the document open, or pass a PDF path for headless Sidecar Overlay mode."
                        ))
                    }
                }
                Err(IpcCallError::Failed(err)) => Err(err),
            }
        }
    }
}

fn call_live_socket(socket_path: &Path, req: &IpcRequest) -> Result<Value, IpcCallError> {
    let resp = IpcClient::call_typed(socket_path, req)?;
    if resp.ok {
        Ok(resp.result)
    } else {
        Err(IpcCallError::Failed(
            resp.error
                .unwrap_or_else(|| "IPC tool call failed without error message".to_string()),
        ))
    }
}

/// Executes a tool directly against Original Backup + Sidecar Overlay.
/// Persists Sidecar Overlay ONLY when modified — NEVER bakes/exports the live PDF.
fn dispatch_headless(
    pdf_path: &Path,
    allow_headless_policy: Option<McpPolicy>,
    tool: &str,
    args: &Value,
) -> Result<Value, String> {
    let paths = DocumentPaths::for_pdf(pdf_path)
        .map_err(|e| format!("invalid PDF path {}: {e}", pdf_path.display()))?;
    let orig_sha = ensure_original_backup(&paths)
        .map_err(|e| format!("failed to prepare Original Backup: {e}"))?;

    // Lazily initialize PDFium only when needed (no sidecar yet or trigger_scan).
    let need_pdf_engine = !paths.sidecar.exists() || tool == "trigger_scan";
    let pdf_engine = if need_pdf_engine {
        PdfiumEngine::open(&paths.orig_backup).ok()
    } else {
        None
    };

    let mut doc = if paths.sidecar.exists() {
        let sc = load_sidecar(&paths.sidecar)
            .map_err(|e| format!("failed to load Sidecar Overlay: {e}"))?;
        let mut d = Document::new(
            paths.live_pdf,
            paths.orig_backup,
            paths.sidecar,
            sc.pages,
            sc.orig_sha256,
        );
        d.last_export_sha256 = sc.last_export_sha256;
        d.export_guides = sc.export_guides;
        d.auto_expand = sc.auto_expand;
        d.side_canvas = sc.side_canvas;
        d.mcp_policy = sc.mcp_policy;
        d.language = sc.language;
        d.proposals = sc.proposals;
        d.bookmarks = sc.bookmarks;
        d.sync_id_counter();
        d
    } else {
        let eng = pdf_engine
            .as_ref()
            .ok_or_else(|| "failed to open PDF and no existing Sidecar Overlay found".to_string())?;
        let pages: Vec<PageState> = (0..eng.page_count())
            .map(|i| {
                let (w, h) = eng.page_size(i).unwrap_or((595.0, 842.0));
                PageState::new_original(i, w, h)
            })
            .collect();
        Document::new(
            paths.live_pdf,
            paths.orig_backup,
            paths.sidecar,
            pages,
            orig_sha,
        )
    };

    let saved_policy = doc.mcp_policy;
    if let Some(override_policy) = allow_headless_policy {
        doc.mcp_policy = override_policy;
    }

    let ocr_backend = if tool == "trigger_scan" {
        Some(HybridOcrBackend::default())
    } else {
        None
    };

    let result = execute_tool_on_doc(
        &mut doc,
        pdf_engine.as_ref().map(|e| e as &dyn PdfEngine),
        ocr_backend.as_ref().map(|o| o as &dyn crate::engine::OcrBackend),
        tool,
        args,
    );

    // Restore original persisted policy so CLI override doesn't silently modify the document.
    doc.mcp_policy = saved_policy;

    if result.is_ok() && doc.dirty {
        save_sidecar(&doc, true).map_err(|e| format!("failed to save Sidecar Overlay: {e}"))?;
    }

    result
}

fn write_jsonrpc_result<W: Write>(writer: &mut W, id: Value, result: Value) -> io::Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    });
    write_line_json(writer, &msg)
}

fn write_jsonrpc_error<W: Write>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> io::Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    });
    write_line_json(writer, &msg)
}

fn write_line_json<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::ipc::{IpcResponse, IpcServer};
    use crate::model::{FieldSource, FieldType, FillableField, Rect};
    use std::fs;
    use std::io::Cursor;
    use std::thread;
    use std::time::Duration;

    fn parse_responses(buf: &[u8]) -> Vec<Value> {
        String::from_utf8(buf.to_vec())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }

    #[test]
    fn jsonrpc_stdio_protocol_round_trip() {
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"0.1"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_document_overview","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"denied_tool","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"unknown/method"}"#,
            r#"{"jsonrpc":"2.0","method":"unknown/notification"}"#,
            r#"{not valid json"#,
        ]
        .join("\n");

        let mut out = Vec::new();
        run_stdio_server_with_handler(Cursor::new(input), &mut out, |name, _args| match name {
            "get_document_overview" => Ok(json!({ "page_count": 2 })),
            _ => Err("policy: never".to_string()),
        })
        .unwrap();

        let resps = parse_responses(&out);
        // 2 notifications emit no responses -> 8 responses total.
        assert_eq!(resps.len(), 8);

        assert_eq!(resps[0]["id"], 1);
        assert_eq!(resps[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resps[0]["result"]["serverInfo"]["name"], "covalence");
        assert_eq!(resps[0]["result"]["capabilities"], json!({ "tools": {} }));

        assert_eq!(resps[1]["id"], 2);
        assert_eq!(resps[1]["result"], json!({}));

        assert_eq!(resps[2]["id"], 3);
        assert_eq!(resps[2]["result"]["tools"].as_array().unwrap().len(), 8);

        assert_eq!(resps[3]["id"], 4);
        assert_eq!(resps[3]["result"]["isError"], false);
        let payload: Value =
            serde_json::from_str(resps[3]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["page_count"], 2);

        assert_eq!(resps[4]["id"], 5);
        assert_eq!(resps[4]["result"]["isError"], true);
        assert!(resps[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("policy: never"));

        assert_eq!(resps[5]["id"], 6);
        assert_eq!(resps[5]["error"]["code"], -32602);

        assert_eq!(resps[6]["id"], 7);
        assert_eq!(resps[6]["error"]["code"], -32601);

        assert_eq!(resps[7]["id"], Value::Null);
        assert_eq!(resps[7]["error"]["code"], -32700);
    }

    #[test]
    fn headless_sidecar_mode_persists_proposals_without_baking_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("form.pdf");
        let original_bytes = b"%PDF-1.4 dummy test bytes";
        fs::write(&pdf_path, original_bytes).unwrap();

        let paths = DocumentPaths::for_pdf(&pdf_path).unwrap();
        let orig_sha = ensure_original_backup(&paths).unwrap();

        let mut page = PageState::new_original(0, 612.0, 792.0);
        page.scanned = true;
        let field = FillableField::new(
            0,
            Rect::new(50.0, 100.0, 150.0, 18.0),
            FieldType::SingleLineText,
            FieldSource::DetectedDigital,
        );
        let field_id = field.id.0.clone();
        page.fields.push(field);

        let doc = Document::new(
            paths.live_pdf.clone(),
            paths.orig_backup.clone(),
            paths.sidecar.clone(),
            vec![page],
            orig_sha,
        );
        // Saved policy is Never.
        assert_eq!(doc.mcp_policy, McpPolicy::Never);
        save_sidecar(&doc, true).unwrap();

        // Without override -> denied.
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"propose_fills","arguments":{{"fills":[{{"field_id":"{field_id}","value":"Proposed"}}]}}}}}}"#
        );
        let mut out_denied = Vec::new();
        run_stdio_server(
            Cursor::new(&req),
            &mut out_denied,
            McpTransportMode::Headless {
                pdf_path: pdf_path.clone(),
                allow_headless_policy: None,
            },
        )
        .unwrap();
        let denied = parse_responses(&out_denied);
        assert_eq!(denied[0]["result"]["isError"], true);

        // With explicit allow_headless_policy override -> succeeds and saves sidecar ONLY.
        let mut out_ok = Vec::new();
        run_stdio_server(
            Cursor::new(&req),
            &mut out_ok,
            McpTransportMode::Headless {
                pdf_path: pdf_path.clone(),
                allow_headless_policy: Some(McpPolicy::ThisDocument),
            },
        )
        .unwrap();
        let ok = parse_responses(&out_ok);
        assert_eq!(ok[0]["result"]["isError"], false);

        // Live PDF must remain byte-for-byte untouched!
        assert_eq!(fs::read(&pdf_path).unwrap(), original_bytes);

        // Proposal persisted in sidecar while original saved McpPolicy::Never is preserved!
        let reloaded = load_sidecar(&paths.sidecar).unwrap();
        assert_eq!(reloaded.mcp_policy, McpPolicy::Never);
        assert_eq!(reloaded.proposals.len(), 1);
        assert_eq!(reloaded.proposals[0].value, "Proposed");
        assert_eq!(reloaded.pages[0].fields[0].value, "");
    }

    #[test]
    fn auto_mode_prefers_live_socket_and_does_not_bypass_denial() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("gui.sock");
        let server = IpcServer::bind(&sock).unwrap();

        let pdf_path = dir.path().join("doc.pdf");
        fs::write(&pdf_path, b"%PDF-1.4").unwrap();
        let paths = DocumentPaths::for_pdf(&pdf_path).unwrap();
        let orig_sha = ensure_original_backup(&paths).unwrap();
        let mut doc = Document::new(
            paths.live_pdf,
            paths.orig_backup,
            paths.sidecar,
            vec![PageState::new_original(0, 612.0, 792.0)],
            orig_sha,
        );
        doc.mcp_policy = McpPolicy::Always;
        save_sidecar(&doc, true).unwrap();

        let sock_clone = sock.clone();
        let pdf_clone = pdf_path.clone();
        let handle = thread::spawn(move || {
            let input = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_document_overview","arguments":{}}}"#;
            let mut out = Vec::new();
            run_stdio_server(
                Cursor::new(input),
                &mut out,
                McpTransportMode::Auto {
                    socket_path: sock_clone,
                    pdf_path: Some(pdf_clone),
                    allow_headless_policy: Some(McpPolicy::Always),
                },
            )
            .unwrap();
            parse_responses(&out)
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut handled = 0;
        while handled < 1 && std::time::Instant::now() < deadline {
            handled += server
                .accept_and_handle(|_req| IpcResponse::err("denied by live GUI policy: never"))
                .unwrap();
            if handled < 1 {
                thread::sleep(Duration::from_millis(5));
            }
        }

        let resps = handle.join().unwrap();
        assert_eq!(handled, 1);
        assert_eq!(resps[0]["result"]["isError"], true);
        assert!(resps[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("denied by live GUI"));
    }

    #[test]
    fn auto_mode_falls_back_to_headless_when_socket_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let missing_sock = dir.path().join("no_gui.sock");
        let pdf_path = dir.path().join("doc.pdf");
        fs::write(&pdf_path, b"%PDF-1.4").unwrap();
        let paths = DocumentPaths::for_pdf(&pdf_path).unwrap();
        let orig_sha = ensure_original_backup(&paths).unwrap();
        let mut doc = Document::new(
            paths.live_pdf,
            paths.orig_backup,
            paths.sidecar,
            vec![PageState::new_original(0, 612.0, 792.0)],
            orig_sha,
        );
        doc.mcp_policy = McpPolicy::ThisDocument;
        save_sidecar(&doc, true).unwrap();

        let input = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_document_overview","arguments":{}}}"#;
        let mut out = Vec::new();
        run_stdio_server(
            Cursor::new(input),
            &mut out,
            McpTransportMode::Auto {
                socket_path: missing_sock,
                pdf_path: Some(pdf_path),
                allow_headless_policy: None,
            },
        )
        .unwrap();

        let resps = parse_responses(&out);
        assert_eq!(resps[0]["result"]["isError"], false);
        let payload: Value =
            serde_json::from_str(resps[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["page_count"], 1);
        assert_eq!(payload["file_name"], "doc.pdf");
    }
}
