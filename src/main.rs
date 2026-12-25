use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use covalence::app::AppConfig;
use covalence::engine::{HybridOcrBackend, OcrBackend, PdfEngine};
use covalence::mcp::{default_socket_path, run_stdio_server, McpTransportMode};
use covalence::model::{McpPolicy, PageKind};
use covalence::storage::{export_shareable_pdf_with_options, save_sidecar};
use covalence::wayland::{open_document, run_gui};

fn print_usage() {
    eprintln!(
        "covalence {} — minimal-dependency native Wayland PDF editor\n\
         \n\
         USAGE:\n\
           covalence <document.pdf>                       Open PDF in native Wayland GUI\n\
           covalence --mcp [document.pdf] [--allow-mcp]   Run local-only MCP server on stdio\n\
           covalence --scan <document.pdf>                Run hybrid OCR/CV scan & cache sidecar\n\
           covalence --export <document.pdf> [-o out.pdf] [--force]\n\
                                                          Bake shareable PDF from backup + sidecar\n\
           covalence --help | --version\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return if args.is_empty() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        };
    }

    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("covalence {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let config = AppConfig::load_default();

    // Local-only MCP server over stdio
    if args[0] == "--mcp" {
        let mut pdf_path: Option<PathBuf> = None;
        let mut allow_mcp = false;
        let mut socket_path = default_socket_path();

        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--allow-mcp" => allow_mcp = true,
                "--socket" if i + 1 < args.len() => {
                    socket_path = PathBuf::from(&args[i + 1]);
                    i += 1;
                }
                other if !other.starts_with('-') => pdf_path = Some(PathBuf::from(other)),
                other => {
                    eprintln!("unknown option: {other}");
                    return ExitCode::from(2);
                }
            }
            i += 1;
        }

        let policy_override = if allow_mcp {
            Some(McpPolicy::ThisDocument)
        } else if config.mcp_policy != McpPolicy::Never {
            Some(config.mcp_policy)
        } else {
            None
        };

        let mode = match pdf_path {
            Some(p) => McpTransportMode::Auto {
                socket_path,
                pdf_path: Some(p),
                allow_headless_policy: policy_override,
            },
            None => McpTransportMode::LiveSocket { socket_path },
        };

        let stdin = io::stdin();
        let stdout = io::stdout();
        if let Err(e) = run_stdio_server(stdin.lock(), stdout.lock(), mode) {
            eprintln!("MCP server error: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    // Headless scan & cache
    if args[0] == "--scan" {
        let Some(path) = args.get(1) else {
            eprintln!("usage: covalence --scan <document.pdf>");
            return ExitCode::from(2);
        };
        let pdf_path = PathBuf::from(path);
        let (mut doc, pdf_engine) = match open_document(&pdf_path, &config) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error opening {}: {e}", pdf_path.display());
                return ExitCode::FAILURE;
            }
        };
        let ocr = HybridOcrBackend::new(
            config.tesseract_lang_string(),
            env::var("TESSDATA_PREFIX").ok(),
        );
        let mut total_fields = 0usize;
        for (idx, pg) in doc.pages.iter_mut().enumerate() {
            if let PageKind::Original { orig_page_index } = pg.kind {
                let digital = pdf_engine.extract_digital(orig_page_index).ok();
                let need_raster = digital
                    .as_ref()
                    .map_or(true, |d| d.chars.len() < 8 || d.paths.is_empty() || d.has_large_image);
                let rendered = if need_raster {
                    pdf_engine.render_page(orig_page_index, 150.0).ok()
                } else {
                    None
                };
                let res = ocr.scan_page(
                    idx,
                    pg.base_width,
                    pg.base_height,
                    digital.as_ref(),
                    rendered.as_ref(),
                );
                total_fields += res.fields.len();
                pg.merge_scan_results_full(
                    res.ocr_words,
                    res.fields,
                    res.detected_images,
                    res.is_scanned_image_page,
                );
            }
        }
        if let Err(e) = save_sidecar(&doc, true) {
            eprintln!("failed to save sidecar: {e}");
            return ExitCode::FAILURE;
        }
        println!(
            "Scanned {} page(s) of {} — {} Fillable Field(s) cached.",
            doc.page_count(),
            pdf_path.display(),
            total_fields
        );
        return ExitCode::SUCCESS;
    }

    // Headless shareable PDF export
    if args[0] == "--export" {
        let Some(path) = args.get(1) else {
            eprintln!("usage: covalence --export <document.pdf> [-o out.pdf] [--force]");
            return ExitCode::from(2);
        };
        let pdf_path = PathBuf::from(path);
        let mut out_path = pdf_path.clone();
        let mut force = false;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "-o" | "--output" if i + 1 < args.len() => {
                    out_path = PathBuf::from(&args[i + 1]);
                    i += 1;
                }
                "--force" => force = true,
                _ => {}
            }
            i += 1;
        }

        let (mut doc, _pdf_engine) = match open_document(&pdf_path, &config) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error opening {}: {e}", pdf_path.display());
                return ExitCode::FAILURE;
            }
        };
        match export_shareable_pdf_with_options(
            &mut doc,
            &out_path,
            force,
            config.pressure_gamma,
            config.min_font_size_pt,
        ) {
            Ok(_) => {
                let _ = save_sidecar(&doc, true);
                println!("Exported shareable PDF to {}", out_path.display());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("export failed: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Default: open Wayland GUI
    let pdf_path = PathBuf::from(&args[0]);
    if let Err(e) = run_gui(&pdf_path, config) {
        eprintln!("covalence error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
