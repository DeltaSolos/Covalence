use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use covalence::app::{AppConfig, SessionState};
use covalence::engine::{HybridOcrBackend, OcrBackend, PdfEngine};
use covalence::mcp::{
    default_socket_path, run_stdio_server, try_forward_open_tabs, McpTransportMode,
};
use covalence::model::{McpPolicy, PageKind};
use covalence::storage::{
    create_blank_notebook_pdf, default_notebook_path, export_shareable_pdf_full,
    parse_export_page_range, save_sidecar, ExportOptions, NotebookPageSize,
};
use covalence::wayland::{open_document, run_gui_diff, run_gui_with_session};

fn print_usage() {
    eprintln!(
        "covalence {} — minimal-dependency native Wayland PDF editor\n\
         \n\
         USAGE:\n\
           covalence [--new-window] [--restore] [doc1.pdf doc2.pdf ...]\n\
                                                          Open PDF(s) as tabs, or launch Welcome Screen when no files given\n\
           covalence --new-note [path.pdf]                Create & open a standalone blank notebook\n\
           covalence --diff <a.pdf> <b.pdf>               Open Visual & Text PDF Diff comparison mode\n\
           covalence --mcp [document.pdf] [--allow-mcp]   Run local-only MCP server on stdio\n\
           covalence --scan <document.pdf>                Run hybrid OCR/CV scan & cache sidecar\n\
           covalence --export <document.pdf> [--pages 1-5,8] [--clean] [-o out.pdf] [--force]\n\
                                                          Bake shareable PDF from backup + sidecar\n\
           covalence --help | --version\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let config = AppConfig::load_default();

    if args.is_empty() {
        let restore = config.restore_session && SessionState::load_default().is_some();
        if let Err(e) = run_gui_with_session(&[], config, restore) {
            eprintln!("covalence error: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("covalence {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    // Visual & Text PDF Diff comparison (`covalence --diff a.pdf b.pdf`)
    if args[0] == "--diff" {
        let (Some(a), Some(b)) = (args.get(1), args.get(2)) else {
            eprintln!("usage: covalence --diff <a.pdf> <b.pdf>");
            return ExitCode::from(2);
        };
        if let Err(e) = run_gui_diff(&PathBuf::from(a), &PathBuf::from(b), config) {
            eprintln!("covalence diff error: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    // Standalone notebook creation (`covalence --new-note [path.pdf]`)
    if args[0] == "--new-note" {
        let dest = if let Some(p) = args.get(1) {
            PathBuf::from(p)
        } else {
            let dir = dirs::document_dir()
                .filter(|d| d.is_dir())
                .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            default_notebook_path(&dir, None)
        };
        let (w, h) = NotebookPageSize::A4.dimensions_pt();
        let created = match create_blank_notebook_pdf(&dest, w, h, config.default_margin_guide) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("failed to create notebook: {e}");
                return ExitCode::FAILURE;
            }
        };
        if try_forward_open_tabs(&default_socket_path(), &[created.clone()]) {
            return ExitCode::SUCCESS;
        }
        if let Err(e) = run_gui_with_session(&[created], config, false) {
            eprintln!("covalence error: {e}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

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
                    .map_or(true, |d| d.chars.len() < 8 || d.has_large_image);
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
            eprintln!(
                "usage: covalence --export <document.pdf> [--pages 1-5,8] [--clean] [-o out.pdf] [--force]"
            );
            return ExitCode::from(2);
        };
        let pdf_path = PathBuf::from(path);
        let mut out_path = pdf_path.clone();
        let mut force = false;
        let mut clean_copy = false;
        let mut pages_spec: Option<String> = None;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "-o" | "--output" if i + 1 < args.len() => {
                    out_path = PathBuf::from(&args[i + 1]);
                    i += 1;
                }
                "--pages" | "-p" if i + 1 < args.len() => {
                    pages_spec = Some(args[i + 1].clone());
                    i += 1;
                }
                "--clean" => clean_copy = true,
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
        let page_range = match pages_spec {
            Some(ref spec) => match parse_export_page_range(spec, doc.page_count()) {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("invalid --pages '{spec}': {e}");
                    return ExitCode::from(2);
                }
            },
            None => None,
        };
        let opts = ExportOptions {
            force_overwrite: force,
            pressure_gamma: config.pressure_gamma,
            min_font_size_pt: config.min_font_size_pt,
            page_range,
            clean_copy,
            ..ExportOptions::default()
        };
        match export_shareable_pdf_full(&mut doc, &out_path, &opts, None) {
            Ok(_) => {
                if !clean_copy && opts.page_range.is_none() {
                    let _ = save_sidecar(&doc, true);
                }
                println!("Exported shareable PDF to {}", out_path.display());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("export failed: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Default: open Wayland GUI (routing to running instance as tabs unless --new-window!)
    let mut new_window = false;
    let mut force_restore = false;
    let mut pdf_paths: Vec<PathBuf> = Vec::new();
    for a in &args {
        match a.as_str() {
            "--new-window" | "-n" => new_window = true,
            "--restore" | "--session" => force_restore = true,
            other if !other.starts_with('-') => pdf_paths.push(PathBuf::from(other)),
            other => {
                eprintln!("unknown option: {other}");
                return ExitCode::from(2);
            }
        }
    }
    if !new_window && !pdf_paths.is_empty() && try_forward_open_tabs(&default_socket_path(), &pdf_paths)
    {
        return ExitCode::SUCCESS;
    }
    if let Err(e) = run_gui_with_session(&pdf_paths, config, force_restore) {
        eprintln!("covalence error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
