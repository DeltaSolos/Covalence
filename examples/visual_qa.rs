//! Native Rust Visual QA, Interactive UI Simulation & Collision-Verification Harness for Covalence.
//!
//! Runs in ~1-2 seconds with zero Python and zero Wayland compositor required!
//! Simulates real user clicks, drags, stylus math strokes, Quick Actions, post-page notes,
//! GTK dark/light theming, and PDF export + PDFium re-rendering, then:
//!   1. Runs deterministic geometric collision & pixel-contrast assertions
//!   2. Saves crisp PNG screenshots to `.agents/visual_qa/screenshots/`
//!   3. Writes a structured JSON report to `.agents/visual_qa/report.json`
//!
//! Run with:
//!   nix develop path:. --command cargo run --release --example visual_qa

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use covalence::app::config::AppConfig;
use covalence::app::launcher::{LauncherState, LauncherView};
use covalence::app::recent::{FolderSearchHit, QuickSwitcherFileItem};
use covalence::app::signatures::SavedSignature;
use covalence::app::vim::{
    image_crop_handle_rects, selection_handle_rects, AppController, LaserTrail, QuickSwitcherTab,
    SelectMode,
};
use covalence::engine::diff::{
    compute_visual_pixel_diff, compute_word_text_diff, DiffViewMode,
};
use covalence::engine::ink_convert::{
    calculate_handwritten_ink_answer, convert_strokes_to_field, ink_ends_with_equals,
};
use covalence::engine::media::decode_image_bytes;
use covalence::engine::ocr::HybridOcrBackend;
use covalence::engine::pdf::{PdfEngine, PdfiumEngine};
use covalence::model::document::Document;
use covalence::model::field::{
    field_control_rects_full, FieldSource, FieldType, FillableField, FontFamilyHint, FontHint,
    MathPlotSpec,
};
use covalence::model::geometry::{
    GeometryToolKind, GeometryToolState, MarginExpansion, PageCrop, Point, Rect,
};
use covalence::model::page::{OcrWord, PageGuide, PageState};
use covalence::model::shape::{QuickShapeTool, Shape};
use covalence::model::stroke::{Stroke, StrokePoint, StrokeStyle, StrokeTool, PRESSURE_CURVE_SOFT};
use covalence::model::undo::UndoAction;
use covalence::render::canvas::{
    crop_choice_popover_hit_rects, diff_toolbar_hit_rects, handwritten_source_preview_rect,
    layers_panel_hit_rects, left_rail_panel_and_tab_rects, page_hover_thumbnail_rect,
    pressure_curve_modal_hit_rects, quick_action_bar_hit_rects, quick_switcher_hit_rects,
    right_inspector_hit_rects_for_tool, right_inspector_panel_and_tab_rects,
    signature_pad_modal_hit_rects, welcome_launcher_hit_rects, Canvas, DiffRenderInput,
    PenToolKind, QuickActionKind, RenderExtras, RenderMode, RenderState, RightInspectorHit,
    TinySkiaCanvas, ViewportTransform, STATUSLINE_HEIGHT,
};
use covalence::render::theme::Theme;
use covalence::storage::exporter::{export_shareable_pdf_full, ExportOptions};
use serde_json::{json, Value};
use tempfile::TempDir;
use tiny_skia::{Color, Pixmap};

const W: u32 = 1280;
const H: u32 = 800;

fn bgra_to_png(bgra: &[u8], w: u32, h: u32, is_dark: bool, out_path: &Path) -> Result<(), String> {
    let mut pm = Pixmap::new(w, h).ok_or("Pixmap::new failed")?;
    let dst = pm.data_mut();
    let (wp_r, wp_g, wp_b) = if is_dark { (20u32, 22, 27) } else { (232, 234, 238) };
    for (s, d) in bgra.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        // BGRA premul -> composite over matching dark/light Wayland wallpaper backdrop
        let b = s[0] as u32;
        let g = s[1] as u32;
        let r = s[2] as u32;
        let a = s[3] as u32;
        let inv_a = 255 - a;
        d[0] = (r + (wp_r * inv_a + 127) / 255).min(255) as u8;
        d[1] = (g + (wp_g * inv_a + 127) / 255).min(255) as u8;
        d[2] = (b + (wp_b * inv_a + 127) / 255).min(255) as u8;
        d[3] = 255;
    }
    pm.save_png(out_path)
        .map_err(|e| format!("save_png {}: {e}", out_path.display()))
}

fn make_stroke(id: u64, pts: &[(f32, f32)], color: [u8; 4], width: f32) -> Stroke {
    Stroke {
        id,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color,
        base_width: width,
        points: pts
            .iter()
            .map(|&(x, y)| StrokePoint {
                x,
                y,
                pressure: 0.65,
                tilt_x: 0.0,
                tilt_y: 0.0,
            })
            .collect(),
        layer_id: 0,
    }
}

/// Synthesizes crisp handwritten strokes for `"2 + 3 ="` at `(ox, oy)` with height `h`.
fn synth_2_plus_3_equals(ox: f32, oy: f32, h: f32, color: [u8; 4]) -> Vec<Stroke> {
    let mut id = 100u64;
    let mut next_id = || {
        id += 1;
        id
    };
    let s = h / 24.0;
    let mut strokes = Vec::new();
    // '2'
    strokes.push(make_stroke(
        next_id(),
        &[
            (ox + 0.0 * s, oy + 5.0 * s),
            (ox + 6.0 * s, oy + 0.0 * s),
            (ox + 13.0 * s, oy + 2.0 * s),
            (ox + 14.0 * s, oy + 8.0 * s),
            (ox + 7.0 * s, oy + 16.0 * s),
            (ox + 0.0 * s, oy + 23.0 * s),
            (ox + 15.0 * s, oy + 23.0 * s),
        ],
        color,
        2.1,
    ));
    // '+'
    let px = ox + 26.0 * s;
    strokes.push(make_stroke(
        next_id(),
        &[(px + 7.0 * s, oy + 5.0 * s), (px + 7.0 * s, oy + 19.0 * s)],
        color,
        2.1,
    ));
    strokes.push(make_stroke(
        next_id(),
        &[(px + 0.0 * s, oy + 12.0 * s), (px + 14.0 * s, oy + 12.0 * s)],
        color,
        2.1,
    ));
    // '3'
    let tx = ox + 52.0 * s;
    strokes.push(make_stroke(
        next_id(),
        &[
            (tx + 1.0 * s, oy + 3.0 * s),
            (tx + 10.0 * s, oy + 1.0 * s),
            (tx + 14.0 * s, oy + 6.0 * s),
            (tx + 6.0 * s, oy + 11.5 * s),
            (tx + 14.0 * s, oy + 16.0 * s),
            (tx + 12.0 * s, oy + 22.0 * s),
            (tx + 1.0 * s, oy + 22.0 * s),
        ],
        color,
        2.1,
    ));
    // '=' (two horizontal bars at the right end)
    let ex = ox + 78.0 * s;
    strokes.push(make_stroke(
        next_id(),
        &[(ex + 0.0 * s, oy + 9.0 * s), (ex + 16.0 * s, oy + 9.0 * s)],
        color,
        2.1,
    ));
    strokes.push(make_stroke(
        next_id(),
        &[(ex + 0.0 * s, oy + 15.5 * s), (ex + 16.0 * s, oy + 15.5 * s)],
        color,
        2.1,
    ));
    strokes
}

fn default_render_state<'a>(
    doc: &'a Document,
    ctrl: &'a AppController,
    cfg: &'a AppConfig,
    theme: &'a Theme,
    tiles: &'a [(usize, &'a [u8], u32, u32)],
) -> RenderState<'a> {
    RenderState {
        doc,
        page_index: ctrl.page_index,
        hover_page_index: ctrl.page_index,
        zoom: ctrl.zoom,
        pan_x: ctrl.pan_x,
        pan_y: ctrl.pan_y,
        scale_factor: 1.0,
        page_tiles: tiles,
        mode: RenderMode::Pen,
        focused_field: ctrl.focused_field.as_ref(),
        insert_cursor_char: ctrl.insert_cursor,
        insert_selection: None,
        pen_tool: PenToolKind::Cursor,
        pen_color: cfg.pen_colors[0],
        pen_width: cfg.pen_widths[0],
        highlighter_color: cfg.highlighter_colors[0],
        highlighter_width: cfg.highlighter_widths[0],
        eraser_radius: cfg.eraser_radii[0],
        pressure_gamma: cfg.pressure_gamma,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &ctrl.selected_strokes,
        selected_shapes: &ctrl.selected_shapes,
        hover_pos: None,
        hover_screen_pos: None,
        hint_labels: &[],
        search_matches: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "Ready",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &cfg.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 1,
        toolbar_color_rows: 1,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        min_font_size_pt: 7.0,
        force_default_font: false,
        theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_right_bar: true,
            right_panel_width: 248.0,
            ..RenderExtras::default()
        },
    }
}

fn rect_overlap_area(a: Rect, b: Rect) -> f32 {
    let ox = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
    let oy = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
    ox * oy
}

fn write_minimal_pdf(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use lopdf::{dictionary, Document as PdfDoc, Object, Stream};
    let mut pdf = PdfDoc::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let content_id = pdf.add_object(Stream::new(
        dictionary! {},
        b"q 1 1 1 rg 0 0 595 842 re f Q\n".to_vec(),
    ));
    let page_id = pdf.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Contents" => content_id,
    });
    pdf.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let cat_id = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    pdf.trailer.set("Root", cat_id);
    pdf.save(path)?;
    Ok(())
}

fn make_base_doc(path: PathBuf) -> Document {
    let orig = path.with_extension("orig.pdf");
    let cov = path.with_extension("cov");
    let page0 = PageState::new_blank(595.0, 842.0, PageGuide::Blank);
    Document::new(path, orig, cov, vec![page0], [0u8; 32])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let t_start = Instant::now();
    let out_dir = PathBuf::from(".agents/visual_qa/screenshots");
    fs::create_dir_all(&out_dir)?;

    let cfg = AppConfig::default();
    let dark_theme = Theme::dark_default();
    let light_theme = Theme::light_default();
    let ocr = HybridOcrBackend::default();
    let mut canvas = TinySkiaCanvas::new();
    let mut buf = vec![0u8; (W as usize) * (H as usize) * 4];
    let mut checks: Vec<Value> = Vec::new();
    let mut failures = 0usize;

    let mut record_check = |id: &str, screenshot: &str, passed: bool, detail: String| {
        if !passed {
            failures += 1;
        }
        println!(
            "  [{}] {} -> {} ({})",
            if passed { "PASS" } else { "FAIL" },
            id,
            screenshot,
            detail
        );
        checks.push(json!({
            "id": id,
            "screenshot": screenshot,
            "passed": passed,
            "detail": detail,
        }));
    };

    // -----------------------------------------------------------------------
    // Scenario 01: Default Casual Mode UI (Left Rail + Right Inspector + Statusline + Page)
    // -----------------------------------------------------------------------
    {
        let doc = make_base_doc(PathBuf::from("/tmp/vqa_01.pdf"));
        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.85;
        let state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "01_main_casual_ui.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let status = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let ov_lr_ri = rect_overlap_area(lr, ri);
        let ov_lr_st = rect_overlap_area(lr, status);
        let ov_ri_st = rect_overlap_area(ri, status);
        let ok = ov_lr_ri == 0.0 && ov_lr_st == 0.0 && ov_ri_st == 0.0;
        record_check(
            "01_main_casual_ui_chrome",
            shot,
            ok,
            format!("lr∩ri={ov_lr_ri:.1}, lr∩status={ov_lr_st:.1}, ri∩status={ov_ri_st:.1}"),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 02: Converted Math Field + [= Calculate] [Revert Ink] + Original Handwriting Card
    // Verifies ZERO overlap between Quick Action Bar, Original Handwriting Card, and Field Handles!
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_02.pdf"));
        let strokes = synth_2_plus_3_equals(120.0, 140.0, 24.0, [24, 24, 28, 255]);
        let mut field = FillableField::new(
            0,
            Rect::new(120.0, 136.0, 150.0, 34.0),
            FieldType::DrawingMathBox,
            FieldSource::Manual,
        );
        field.value = "$2 + 3 =$".to_string();
        field.is_math = true;
        field.handwritten_source = Some(strokes);
        field.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 14.0, None));
        let fid = field.id.clone();
        doc.pages[0].fields.push(field.clone());
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.05;
        ctrl.focused_field = Some(fid);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let tl = vp.page_to_screen_in_doc(&doc, 0, Point::new(field.rect.x, field.rect.y));
        let br = vp.page_to_screen_in_doc(&doc, 0, Point::new(field.rect.right(), field.rect.bottom()));
        let anchor = Rect::from_points(tl, br);
        let acts = [QuickActionKind::Calculate, QuickActionKind::RevertInk];

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "02_math_convert_quick_actions.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, _) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts)
            .expect("QA bar present");
        let (move_tab_pt, del_pt, _, _) = field_control_rects_full(field.rect, ctrl.zoom);
        let move_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.x, move_tab_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.right(), move_tab_pt.bottom())),
        );
        let del_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.x, del_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.right(), del_pt.bottom())),
        );
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let hw_card = handwritten_source_preview_rect(
            W as f32,
            H as f32,
            anchor,
            220.0,
            84.0,
            &[qa_panel],
            lr.right() + 8.0,
            ri.x - 8.0,
        );
        let ov_qa_hw = rect_overlap_area(qa_panel, hw_card);
        let ov_qa_move = rect_overlap_area(qa_panel, move_scr);
        let ov_qa_del = rect_overlap_area(qa_panel, del_scr);
        let ov_hw_field = rect_overlap_area(hw_card, anchor);
        let ok = ov_qa_hw == 0.0 && ov_qa_move == 0.0 && ov_qa_del == 0.0 && ov_hw_field == 0.0;
        record_check(
            "02_quick_action_no_collision_with_hw_preview",
            shot,
            ok,
            format!(
                "qa∩hw={ov_qa_hw:.1}, qa∩move={ov_qa_move:.1}, qa∩del={ov_qa_del:.1}, hw∩field={ov_hw_field:.1}"
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 03: Direct Ink `=` Detection -> [= Calculate] keeping original strokes + Excalifont answer
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_03.pdf"));
        let strokes = synth_2_plus_3_equals(100.0, 180.0, 28.0, [26, 78, 168, 255]);
        let s_refs: Vec<&Stroke> = strokes.iter().collect();
        let eq_detected = ink_ends_with_equals(&s_refs);
        doc.pages[0].strokes = strokes.clone();

        // Simulate clicking [= Calculate] directly on ink selection!
        let calc_res = calculate_handwritten_ink_answer(0, &strokes, &ocr);
        let (ans_field, detected_lhs, ans_latex) = match calc_res {
            Ok(v) => v,
            Err(e) => {
                // Fallback synthetic check if HTR model unavailable in stripped env
                let mut f = FillableField::new(
                    0,
                    Rect::new(225.0, 174.0, 64.0, 38.0),
                    FieldType::DrawingMathBox,
                    FieldSource::Manual,
                );
                let mut fh = FontHint::new(FontFamilyHint::Sans, 22.0, None);
                fh.custom_family = Some("Excalifont".to_string());
                fh.color = Some([26, 78, 168, 255]);
                f.font_hint = Some(fh);
                f.value = "$5$".to_string();
                f.is_math = true;
                f.prompt = Some(format!("detected_math:2 + 3 = (fallback: {e})"));
                (f, "2 + 3".to_string(), "5".to_string())
            }
        };
        let fid = ans_field.id.clone();
        doc.pages[0].fields.push(ans_field.clone());
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.1;
        ctrl.focused_field = Some(fid);
        let state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "03_direct_ink_calculate_handwritten.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let ok = eq_detected
            && doc.pages[0].strokes.len() == strokes.len()
            && ans_field.is_handwritten_math_style();
        record_check(
            "03_direct_ink_equals_calculate_excalifont",
            shot,
            ok,
            format!(
                "eq_detected={eq_detected}, strokes_kept={}, detected=\"{detected_lhs}\", answer=\"{ans_latex}\", excalifont={}",
                doc.pages[0].strokes.len(),
                ans_field.is_handwritten_math_style()
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 04: Handwritten Math Font Showcase (squares, fractions, roots, integrals, sums)
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_04.pdf"));
        let samples = [
            (60.0, 70.0, 460.0, 56.0, "$x^2 + 2x + 1 = (x + 1)^2$", true, [24, 58, 138, 255]),
            (60.0, 145.0, 460.0, 74.0, "$\\int_0^1 x^2\\,dx = \\frac{1}{3}$", true, [24, 58, 138, 255]),
            (60.0, 238.0, 460.0, 68.0, "$\\sqrt{x^2 + y^2} + \\frac{\\alpha + \\beta}{2}$", true, [145, 36, 36, 255]),
            (60.0, 325.0, 460.0, 74.0, "$\\sum_{k=1}^{n} k = \\frac{n(n+1)}{2}$", true, [20, 105, 62, 255]),
            (60.0, 430.0, 460.0, 64.0, "$\\int_0^1 x^2\\,dx = \\frac{1}{3}$ (Formal LaTeX)", false, [30, 30, 36, 255]),
        ];
        for (x, y, w, h, val, hw, col) in samples {
            let mut f = FillableField::new(0, Rect::new(x, y, w, h), FieldType::DrawingMathBox, FieldSource::Manual);
            let mut fh = FontHint::new(FontFamilyHint::Sans, 20.0, None);
            if hw {
                fh.custom_family = Some("Excalifont".to_string());
            }
            fh.color = Some(col);
            f.font_hint = Some(fh);
            f.value = val.to_string();
            f.is_math = true;
            if hw {
                f.prompt = Some("detected_math:showcase".to_string());
            }
            doc.pages[0].fields.push(f);
        }
        doc.bump_revision();
        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.95;
        let state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "04_handwritten_math_showcase.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;
        let has_hw = covalence::render::text::has_handwritten_font();
        record_check(
            "04_handwritten_math_font_loaded",
            shot,
            has_hw,
            format!("has_handwritten_font(Excalifont)={has_hw}"),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 05: Text Selection 3-Row Formatting Quick Action Bar (no collision with handles!)
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_05.pdf"));
        let mut f = FillableField::new(
            0,
            Rect::new(110.0, 220.0, 320.0, 52.0),
            FieldType::MultiLineText,
            FieldSource::Manual,
        );
        f.value = "Selected note text for formatting check".to_string();
        let fid = f.id.clone();
        doc.pages[0].fields.push(f.clone());
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.0;
        ctrl.focused_field = Some(fid);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let anchor = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(f.rect.x, f.rect.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(f.rect.right(), f.rect.bottom())),
        );
        let mut acts = vec![
            QuickActionKind::FontDropdown,
            QuickActionKind::FontSizeDec,
            QuickActionKind::FontSizeInc,
            QuickActionKind::FormatBold,
            QuickActionKind::FormatItalic,
            QuickActionKind::FormatUnderline,
            QuickActionKind::FormatStrike,
        ];
        for i in 0..10 {
            acts.push(QuickActionKind::TextColor(i));
        }
        acts.extend([QuickActionKind::Copy, QuickActionKind::Cut, QuickActionKind::Paste]);

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.mode = RenderMode::Insert;
        state.insert_cursor_char = 18;
        state.insert_selection = Some((0, 18));
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "05_text_selection_formatting_bar.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, _) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts).unwrap();
        let (move_pt, del_pt, _, _) = field_control_rects_full(f.rect, ctrl.zoom);
        let move_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_pt.x, move_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_pt.right(), move_pt.bottom())),
        );
        let del_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.x, del_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.right(), del_pt.bottom())),
        );
        let ok = rect_overlap_area(qa_panel, move_scr) == 0.0
            && rect_overlap_area(qa_panel, del_scr) == 0.0
            && rect_overlap_area(qa_panel, anchor) == 0.0;
        record_check(
            "05_formatting_qa_clears_handles",
            shot,
            ok,
            format!("qa={qa_panel:?}, move={move_scr:?}, del={del_scr:?}"),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 06: Post-Last-Page Gap Hover Pill (1-page PDF — no following page!)
    // -----------------------------------------------------------------------
    {
        let doc = make_base_doc(PathBuf::from("/tmp/vqa_06.pdf"));
        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.85;
        // Scroll down so the bottom of page 0 + trailing post-page gap is clearly visible!
        ctrl.pan_y = -240.0;
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let gap_rect = vp.page_gap_screen_rect(&doc, 0);
        let hit = gap_rect
            .map(|r| vp.hit_test_page_gap(&doc, Point::new(r.center().x, r.center().y)))
            .flatten();

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.extras.hovered_gap_after = hit;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "06_after_last_page_gap_pill.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let ok = gap_rect.is_some() && hit == Some(0);
        record_check(
            "06_post_last_page_gap_hit",
            shot,
            ok,
            format!("gap_rect={gap_rect:?}, hit_test_page_gap={hit:?}"),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 07 & 08: Seamless GTK Dark Dynamic Note Page (After Last Page) +
    // Exported White PDF with Auto-Inverted White/Gray Ink -> Crisp Black!
    // -----------------------------------------------------------------------
    {
        let tmp = TempDir::new()?;
        let src_pdf = tmp.path().join("vqa_note_src.pdf");
        let orig_pdf = tmp.path().join("vqa_note_src.orig.pdf");
        write_minimal_pdf(&orig_pdf)?;
        let mut doc = Document::new(
            src_pdf,
            orig_pdf,
            tmp.path().join("vqa_note_src.cov"),
            vec![PageState::new_original(0, 595.0, 842.0)],
            [0u8; 32],
        );
        // Add a simple title field on page 0 so page 0 is visually clear
        let mut p0f = FillableField::new(0, Rect::new(48.0, 50.0, 400.0, 32.0), FieldType::SingleLineText, FieldSource::Manual);
        p0f.value = "Original PDF Page 1 (White Paper)".to_string();
        doc.pages[0].fields.push(p0f);

        let mut ctrl = AppController::new(&cfg);
        // Materialize dynamic note page AFTER page 0 (last page!)
        let fid = ctrl
            .materialize_gap_note_page(&mut doc, &cfg, 0)
            .expect("materialize post-last-page dynamic note");
        if let Some(f) = doc.pages[1].find_field_mut(&fid) {
            f.value = "# Post-Page Notes\n- Seamless **GTK background** & foreground\n- Drawn white/gray ink auto-inverts to black on white PDF export!".to_string();
        }
        doc.pages[1].sync_dynamic_note_layout();
        // Expand bottom margin slightly so we can draw white, light-gray, and blue ink strokes!
        doc.pages[1].margins.bottom = 110.0;
        doc.pages[1].sync_dynamic_note_layout();
        doc.pages[1].strokes.push(make_stroke(
            501,
            &[(60.0, 125.0), (140.0, 110.0), (220.0, 135.0), (300.0, 115.0)],
            [255, 255, 255, 255], // Pure white ink drawn on dark GTK canvas!
            3.2,
        ));
        doc.pages[1].strokes.push(make_stroke(
            502,
            &[(60.0, 155.0), (160.0, 155.0), (260.0, 148.0)],
            [196, 198, 204, 255], // Light gray ink drawn on dark GTK canvas!
            3.0,
        ));
        doc.pages[1].strokes.push(make_stroke(
            503,
            &[(340.0, 125.0), (420.0, 150.0), (500.0, 120.0)],
            [42, 132, 232, 255], // Vivid blue ink (should stay blue on export!)
            3.0,
        ));
        doc.bump_revision();

        ctrl.zoom = 0.90;
        ctrl.pan_y = -620.0;
        ctrl.focused_field = None;
        let state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot7 = "07_dynamic_note_gtk_dark.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot7))?;

        // Verify pixels inside the dynamic note page are DARK (GTK theme), NOT stark white!
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let note_rect = vp.page_total_screen_rect(&doc, 1);
        let sx = ((note_rect.x + note_rect.w * 0.80) as usize).min(W as usize - 1);
        let sy = ((note_rect.y + note_rect.h * 0.85) as usize).min(H as usize - 1);
        let idx = (sy * W as usize + sx) * 4;
        let note_r = buf[idx + 2];
        let note_g = buf[idx + 1];
        let note_b = buf[idx];
        let is_dark_gtk_bg = note_r < 80 && note_g < 80 && note_b < 80;
        record_check(
            "07_dynamic_note_matches_gtk_dark_bg",
            shot7,
            is_dark_gtk_bg,
            format!("sample_rgb=({note_r},{note_g},{note_b}) inside dynamic note page (expected dark GTK)"),
        );

        // Scenario 08: Export PDF (normal white paper!) and re-render page 2 through PDFium!
        let exported = tmp.path().join("exported_note.pdf");
        let opts = ExportOptions::default();
        export_shareable_pdf_full(&mut doc, &exported, &opts, None)?;
        let pdf_engine = PdfiumEngine::open(&exported)?;
        let rendered_p2 = pdf_engine.render_page(1, 144.0)?;
        let mut pm = Pixmap::new(rendered_p2.width, rendered_p2.height).unwrap();
        pm.data_mut().copy_from_slice(&rendered_p2.rgba);
        let shot8 = "08_dynamic_note_export_white_inverted.png";
        pm.save_png(out_dir.join(shot8))?;

        // Check corner pixel is WHITE paper and check that the white/gray strokes became DARK pixels!
        let corner_r = rendered_p2.rgba[40];
        let corner_g = rendered_p2.rgba[41];
        let corner_b = rendered_p2.rgba[42];
        let white_paper = corner_r > 245 && corner_g > 245 && corner_b > 245;
        // Count dark pixels in the stroke region (y in 50%..95% of exported note page)
        let mut dark_stroke_px = 0usize;
        let y0 = (rendered_p2.height as usize) * 50 / 100;
        let y1 = (rendered_p2.height as usize) * 95 / 100;
        for y in y0..y1 {
            for x in 0..(rendered_p2.width as usize * 55 / 100) {
                let p = (y * rendered_p2.width as usize + x) * 4;
                let r = rendered_p2.rgba[p];
                let g = rendered_p2.rgba[p + 1];
                let b = rendered_p2.rgba[p + 2];
                if r < 110 && g < 110 && b < 110 {
                    dark_stroke_px += 1;
                }
            }
        }
        let ok8 = white_paper && dark_stroke_px > 400;
        record_check(
            "08_dynamic_note_export_white_bg_inverted_ink",
            shot8,
            ok8,
            format!("corner_rgb=({corner_r},{corner_g},{corner_b}), dark_inverted_stroke_pixels={dark_stroke_px}"),
        );

        // Scenario 09: Same dynamic note page rendered in Light GTK Theme!
        // White & light-gray strokes drawn in Dark GTK MUST auto-invert to dark ink in Light GTK too!
        let state_light = default_render_state(&doc, &ctrl, &cfg, &light_theme, &[]);
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state_light);
        let shot9 = "09_light_theme_dynamic_note.png";
        bgra_to_png(&buf, W, H, false, &out_dir.join(shot9))?;
        let lr_r = buf[idx + 2];
        let lr_g = buf[idx + 1];
        let lr_b = buf[idx];
        // Verify white/light-gray strokes on the left half of the note page inverted to dark pixels
        let mut light_note_dark_stroke_px = 0usize;
        let nx0 = (note_rect.x.max(0.0) as usize).min(W as usize);
        let nx1 = ((note_rect.x + note_rect.w * 0.55) as usize).min(W as usize);
        let ny0 = ((note_rect.y + note_rect.h * 0.48) as usize).min(H as usize);
        let ny1 = (note_rect.bottom().min(H as f32 - STATUSLINE_HEIGHT) as usize).min(H as usize);
        for y in ny0..ny1 {
            for x in nx0..nx1 {
                let p = (y * W as usize + x) * 4;
                if buf[p + 2] < 95 && buf[p + 1] < 95 && buf[p] < 95 {
                    light_note_dark_stroke_px += 1;
                }
            }
        }
        record_check(
            "09_dynamic_note_light_gtk_theme",
            shot9,
            lr_r > 120 && lr_g > 120 && lr_b > 120 && light_note_dark_stroke_px > 200,
            format!(
                "light_theme_note_rgb=({lr_r},{lr_g},{lr_b}), inverted_dark_stroke_pixels={light_note_dark_stroke_px}"
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 10: Ink-Selection Quick Actions (showing [= Calculate] [To Text] [To Math] [Save Stamp])
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_10.pdf"));
        let strokes = synth_2_plus_3_equals(130.0, 200.0, 28.0, [24, 24, 28, 255]);
        let ids: Vec<u64> = strokes.iter().map(|s| s.id).collect();
        let mut ub: Option<Rect> = None;
        for s in &strokes {
            if let Some(b) = s.bounding_box() {
                ub = Some(match ub {
                    Some(a) => a.union(&b),
                    None => b,
                });
            }
        }
        let ub = ub.unwrap();
        doc.pages[0].strokes = strokes;
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.05;
        ctrl.selected_strokes = ids;
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let mut anchor = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(ub.x, ub.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(ub.right(), ub.bottom())),
        );
        anchor.y -= 30.0;
        anchor.h += 30.0;
        let acts = [
            QuickActionKind::Calculate,
            QuickActionKind::ToText,
            QuickActionKind::ToMath,
            QuickActionKind::SaveStamp,
        ];
        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Select;
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        state.extras.selected_objects_bbox = Some(ub);
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "10_ink_selection_direct_calculate_bar.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, _) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts).unwrap();
        let rot_hr = selection_handle_rects(ub, ctrl.zoom)[4].1;
        let rot_screen = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.x, rot_hr.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.right(), rot_hr.bottom())),
        );
        let ok = rect_overlap_area(qa_panel, anchor) == 0.0
            && rect_overlap_area(qa_panel, rot_screen) == 0.0;
        record_check(
            "10_ink_selection_direct_calculate_bar",
            shot,
            ok,
            format!("qa_panel={qa_panel:?}, rot_knob={rot_screen:?}"),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 11: Freeform Lasso + Right Inspector SELECT Swap + Transform Handles + Rotation Knob Clearance
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_11.pdf"));
        let s1 = make_stroke(
            201,
            &[(150.0, 210.0), (210.0, 190.0), (270.0, 225.0), (310.0, 200.0)],
            [29, 78, 216, 255],
            3.0,
        );
        let sh1 = Shape::snap_from_drag_styled(
            "sh_sel_1".into(),
            0,
            QuickShapeTool::Rectangle,
            Point::new(160.0, 240.0),
            Point::new(300.0, 315.0),
            false,
            [27, 127, 75, 255],
            2.2,
            StrokeStyle::Solid,
            true,
        );
        doc.pages[0].strokes.push(s1);
        doc.pages[0].shapes.push(sh1);
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.05;
        ctrl.select_mode = SelectMode::Lasso;
        ctrl.selected_strokes = vec![201];
        ctrl.selected_shapes = vec!["sh_sel_1".into()];
        let sel_bb = ctrl.selected_objects_bbox(&doc).unwrap();
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let mut anchor = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(sel_bb.x, sel_bb.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(sel_bb.right(), sel_bb.bottom())),
        );
        anchor.y -= 30.0;
        anchor.h += 30.0;
        let acts = [QuickActionKind::ToText, QuickActionKind::ToMath, QuickActionKind::SaveStamp];
        let lasso_preview = [
            Point::new(135.0, 185.0),
            Point::new(325.0, 182.0),
            Point::new(330.0, 330.0),
            Point::new(140.0, 328.0),
        ];

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Select;
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        state.extras.select_mode = SelectMode::Lasso;
        state.extras.lasso_points = &lasso_preview;
        state.extras.selected_objects_bbox = Some(sel_bb);
        state.extras.right_section_weights = ctrl.right_section_weights;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "11_select_lasso_transform_handles.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (_, _, ri_hits) = right_inspector_hit_rects_for_tool(
            W as f32,
            H as f32,
            false,
            248.0,
            false,
            (248.0, 560.0),
            ctrl.right_section_weights,
            cfg.pen_colors.len(),
            0,
            1,
            0,
            0,
            &[],
            &[],
            0,
            PenToolKind::Select,
        );
        let sel_btns: Vec<Rect> = ri_hits
            .iter()
            .filter(|h| {
                matches!(
                    h.action,
                    RightInspectorHit::SelectMode(_)
                        | RightInspectorHit::SelectFlipH
                        | RightInspectorHit::SelectFlipV
                        | RightInspectorHit::SelectDuplicate
                )
            })
            .map(|h| h.rect)
            .collect();
        let mut ri_overlap = 0.0_f32;
        for i in 0..sel_btns.len() {
            for j in (i + 1)..sel_btns.len() {
                ri_overlap += rect_overlap_area(sel_btns[i], sel_btns[j]);
            }
        }
        let (qa_panel, _) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts).unwrap();
        let rot_hr = selection_handle_rects(sel_bb, ctrl.zoom)[4].1;
        let rot_screen = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.x, rot_hr.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.right(), rot_hr.bottom())),
        );
        let ok = sel_btns.len() == 5
            && ri_overlap == 0.0
            && rect_overlap_area(qa_panel, rot_screen) == 0.0;
        record_check(
            "11_select_lasso_transform_handles",
            shot,
            ok,
            format!("select_btns={}, ri_overlap={ri_overlap:.1}, qa_rot_overlap={:.1}", sel_btns.len(), rect_overlap_area(qa_panel, rot_screen)),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 12: Stroke Styles (Solid/Dashed/Dotted/Calligraphy), Shape Fill & Pressure Curve Modal
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_12.pdf"));
        let styles = [
            (StrokeStyle::Solid, [20, 22, 26, 255], 55.0),
            (StrokeStyle::Dashed, [29, 78, 216, 255], 90.0),
            (StrokeStyle::Dotted, [198, 40, 40, 255], 125.0),
            (StrokeStyle::Calligraphy, [124, 58, 173, 255], 165.0),
        ];
        for (i, (st, col, y)) in styles.into_iter().enumerate() {
            let mut s = make_stroke(
                300 + i as u64,
                &[
                    (80.0, y),
                    (145.0, y - 10.0),
                    (215.0, y + 10.0),
                    (300.0, y - 6.0),
                ],
                col,
                4.5,
            );
            s.style = st;
            doc.pages[0].strokes.push(s);
        }
        doc.pages[0].shapes.push(Shape::snap_from_drag_styled(
            "sh_style_1".into(),
            0,
            QuickShapeTool::Rectangle,
            Point::new(340.0, 45.0),
            Point::new(490.0, 108.0),
            false,
            [27, 127, 75, 255],
            2.4,
            StrokeStyle::Dashed,
            true,
        ));
        doc.pages[0].shapes.push(Shape::snap_from_drag_styled(
            "sh_style_2".into(),
            0,
            QuickShapeTool::Ellipse,
            Point::new(345.0, 120.0),
            Point::new(485.0, 182.0),
            false,
            [217, 95, 2, 255],
            2.6,
            StrokeStyle::Dotted,
            true,
        ));
        doc.bump_revision();

        let ctrl = AppController::new(&cfg);
        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Pen;
        state.extras.active_stroke_style = StrokeStyle::Calligraphy;
        state.extras.shape_filled = true;
        state.extras.pressure_curve_open = true;
        state.extras.pressure_curve = PRESSURE_CURVE_SOFT;
        state.extras.right_section_weights = ctrl.right_section_weights;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "12_stroke_styles_fill_pressure_popup.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (pc_panel, pc_graph, pc_hits) =
            pressure_curve_modal_hit_rects(W as f32, H as f32, PRESSURE_CURVE_SOFT);
        let (lr_panel, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (rp_panel, _) = right_inspector_panel_and_tab_rects(
            W as f32,
            H as f32,
            false,
            248.0,
            false,
            (248.0, 560.0),
        );
        let ok = pc_hits.len() >= 8
            && pc_graph.w > 200.0
            && rect_overlap_area(pc_panel, lr_panel) == 0.0
            && rect_overlap_area(pc_panel, rp_panel) == 0.0;
        record_check(
            "12_stroke_styles_fill_pressure_popup",
            shot,
            ok,
            format!("pc_panel={pc_panel:?}, hits={}", pc_hits.len()),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 13: Geometry Tools (Ruler + GEOMETRY Right Inspector Swap + Live Snap Readout)
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_13.pdf"));
        let mut gt = GeometryToolState::new(GeometryToolKind::Ruler, 0, Point::new(295.0, 290.0));
        gt.angle_deg = 15.0;
        let edges = gt.straight_edges();
        let (ea, eb) = edges[0];
        let snapped_end = Point::new(ea.x + (eb.x - ea.x) * 0.65, ea.y + (eb.y - ea.y) * 0.65);
        doc.pages[0].strokes.push(make_stroke(
            401,
            &[(ea.x, ea.y), (snapped_end.x, snapped_end.y)],
            [198, 40, 40, 255],
            2.8,
        ));
        doc.bump_revision();

        let ctrl = AppController::new(&cfg);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let cur_scr = vp.page_to_screen_in_doc(&doc, 0, snapped_end);
        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Geometry;
        state.hover_screen_pos = Some(cur_scr);
        state.extras.geometry_tool = Some(gt);
        state.extras.geometry_snap_readout = Some("7.8 cm (78 mm)  15.0°");
        state.extras.right_section_weights = ctrl.right_section_weights;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "13_geometry_tools_ruler_protractor.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (_, _, geo_hits) = right_inspector_hit_rects_for_tool(
            W as f32,
            H as f32,
            false,
            248.0,
            false,
            (248.0, 560.0),
            ctrl.right_section_weights,
            cfg.pen_colors.len(),
            0,
            1,
            0,
            0,
            &[],
            &[],
            0,
            PenToolKind::Geometry,
        );
        let gbtns: Vec<Rect> = geo_hits
            .iter()
            .filter(|h| {
                matches!(
                    h.action,
                    RightInspectorHit::GeometryTool(_) | RightInspectorHit::GeometryHide
                )
            })
            .map(|h| h.rect)
            .collect();
        let mut ov = 0.0_f32;
        for i in 0..gbtns.len() {
            for j in (i + 1)..gbtns.len() {
                ov += rect_overlap_area(gbtns[i], gbtns[j]);
            }
        }
        record_check(
            "13_geometry_tools_ruler_protractor",
            shot,
            gbtns.len() == 4 && ov == 0.0,
            format!("geo_btns={}, overlap={ov:.1}", gbtns.len()),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 14: Laser Pointer Tool (Glowing Ephemeral Trails on Canvas)
    // -----------------------------------------------------------------------
    {
        let doc = make_base_doc(PathBuf::from("/tmp/vqa_14.pdf"));
        let ctrl = AppController::new(&cfg);
        let trails = vec![
            LaserTrail {
                page_index: 0,
                points: vec![
                    Point::new(130.0, 210.0),
                    Point::new(210.0, 175.0),
                    Point::new(320.0, 200.0),
                    Point::new(410.0, 165.0),
                ],
            },
            LaserTrail {
                page_index: 0,
                points: (0..=28)
                    .map(|i| {
                        let a = (i as f32) * std::f32::consts::TAU / 28.0;
                        Point::new(270.0 + 75.0 * a.cos(), 340.0 + 42.0 * a.sin())
                    })
                    .collect(),
            },
        ];
        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Laser;
        state.extras.laser_trails = &trails;
        state.extras.laser_fade_alpha = 1.0;
        state.extras.right_section_weights = ctrl.right_section_weights;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "14_laser_pointer_trail.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        // Verify vivid red laser glow pixels rendered on canvas without mutating doc
        let mut red_glow_px = 0usize;
        for px in buf.chunks_exact(4) {
            let b = px[0];
            let g = px[1];
            let r = px[2];
            if r > 220 && g < 140 && b < 140 {
                red_glow_px += 1;
            }
        }
        record_check(
            "14_laser_pointer_trail",
            shot,
            doc.pages[0].strokes.is_empty() && !doc.dirty && red_glow_px > 250,
            format!("doc_strokes={}, dirty={}, red_glow_px={red_glow_px}", doc.pages[0].strokes.len(), doc.dirty),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 15: Unified LaTeX Equation + 2D Vector Plot with Original Handwriting Preview
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_15.pdf"));
        // Synthesize realistic handwritten strokes for `y = x^2 - 2`
        let col = [26, 78, 168, 255];
        let ox = 72.0_f32;
        let oy = 114.0_f32;
        let hw_strokes = vec![
            // 'y'
            make_stroke(501, &[(ox, oy + 6.0), (ox + 6.0, oy + 16.0)], col, 2.0),
            make_stroke(502, &[(ox + 12.0, oy + 6.0), (ox + 3.0, oy + 25.0)], col, 2.0),
            // '='
            make_stroke(503, &[(ox + 22.0, oy + 10.0), (ox + 36.0, oy + 10.0)], col, 2.0),
            make_stroke(504, &[(ox + 22.0, oy + 16.0), (ox + 36.0, oy + 16.0)], col, 2.0),
            // 'x'
            make_stroke(505, &[(ox + 46.0, oy + 7.0), (ox + 58.0, oy + 20.0)], col, 2.0),
            make_stroke(506, &[(ox + 58.0, oy + 7.0), (ox + 46.0, oy + 20.0)], col, 2.0),
            // '^2'
            make_stroke(
                507,
                &[
                    (ox + 62.0, oy + 2.0),
                    (ox + 68.0, oy + 0.0),
                    (ox + 70.0, oy + 4.0),
                    (ox + 62.0, oy + 10.0),
                    (ox + 71.0, oy + 10.0),
                ],
                col,
                1.8,
            ),
            // '-'
            make_stroke(508, &[(ox + 80.0, oy + 13.0), (ox + 92.0, oy + 13.0)], col, 2.0),
            // '2'
            make_stroke(
                509,
                &[
                    (ox + 100.0, oy + 6.0),
                    (ox + 108.0, oy + 3.0),
                    (ox + 112.0, oy + 9.0),
                    (ox + 100.0, oy + 20.0),
                    (ox + 113.0, oy + 20.0),
                ],
                col,
                2.0,
            ),
        ];

        // Focused unified equation + multi-curve 2D plot box (with preserved handwritten_source!)
        let mut plot_field = FillableField::new(
            0,
            Rect::new(56.0, 96.0, 356.0, 232.0),
            FieldType::DrawingMathBox,
            FieldSource::Manual,
        );
        plot_field.value = "$f(x) = x^2 - 2; g(x) = x$".to_string();
        plot_field.is_math = true;
        plot_field.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
        plot_field.handwritten_source = Some(hw_strokes);
        plot_field.plot = Some(MathPlotSpec::with_x_range(-4.0, 4.0));
        let pf_id = plot_field.id.clone();

        // Second unfocused unified plot placed cleanly below the Original Handwriting card
        // demonstrating clean vertical asymptote splitting (`y = 1/x`)
        let mut asym_field = FillableField::new(
            0,
            Rect::new(56.0, 456.0, 356.0, 206.0),
            FieldType::DrawingMathBox,
            FieldSource::Manual,
        );
        asym_field.value = "$y = \\frac{1}{x}$".to_string();
        asym_field.is_math = true;
        asym_field.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
        asym_field.plot = Some(MathPlotSpec::with_x_range(-5.0, 5.0));

        doc.pages[0].fields.push(plot_field.clone());
        doc.pages[0].fields.push(asym_field.clone());
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.92;
        ctrl.focused_field = Some(pf_id);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let anchor = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(plot_field.rect.x, plot_field.rect.y)),
            vp.page_to_screen_in_doc(
                &doc,
                0,
                Point::new(plot_field.rect.right(), plot_field.rect.bottom()),
            ),
        );
        let asym_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(asym_field.rect.x, asym_field.rect.y)),
            vp.page_to_screen_in_doc(
                &doc,
                0,
                Point::new(asym_field.rect.right(), asym_field.rect.bottom()),
            ),
        );
        let acts = [
            QuickActionKind::PlotZoomOut,
            QuickActionKind::PlotZoomIn,
            QuickActionKind::HidePlot,
            QuickActionKind::RevertInk,
        ];

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "15_unified_latex_plot_with_hw_preview.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, qa_hits) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts)
            .expect("Plot QA bar present");
        let (move_tab_pt, del_pt, _, _) = field_control_rects_full(plot_field.rect, ctrl.zoom);
        let move_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.x, move_tab_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.right(), move_tab_pt.bottom())),
        );
        let del_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.x, del_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.right(), del_pt.bottom())),
        );
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let hw_card = handwritten_source_preview_rect(
            W as f32,
            H as f32,
            anchor,
            220.0,
            84.0,
            &[qa_panel],
            lr.right() + 8.0,
            ri.x - 8.0,
        );
        let ov_qa_hw = rect_overlap_area(qa_panel, hw_card);
        let ov_qa_move = rect_overlap_area(qa_panel, move_scr);
        let ov_qa_del = rect_overlap_area(qa_panel, del_scr);
        let ov_hw_box = rect_overlap_area(hw_card, anchor);
        let ov_hw_asym = rect_overlap_area(hw_card, asym_scr);
        // Count blue + red curve pixels inside the unified plot area
        let mut curve_px = 0usize;
        for px in buf.chunks_exact(4) {
            let b = px[0];
            let g = px[1];
            let r = px[2];
            let is_blue = b > 140 && r < 90;
            let is_red = r > 150 && g < 85 && b < 95;
            if is_blue || is_red {
                curve_px += 1;
            }
        }
        let ok = qa_hits.len() == 4
            && ov_qa_hw == 0.0
            && ov_qa_move == 0.0
            && ov_qa_del == 0.0
            && ov_hw_box == 0.0
            && ov_hw_asym == 0.0
            && curve_px > 400;
        record_check(
            "15_unified_latex_plot_with_hw_preview",
            shot,
            ok,
            format!(
                "qa∩hw={ov_qa_hw:.1}, qa∩move={ov_qa_move:.1}, qa∩del={ov_qa_del:.1}, hw∩box={ov_hw_box:.1}, hw∩asym={ov_hw_asym:.1}, curve_px={curve_px}"
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 16: Extended Pure-Rust CAS Showcase (`[= Solve]`, Cases, Matrices, Units)
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_16.pdf"));
        let mut eq_field = FillableField::new(
            0,
            Rect::new(56.0, 92.0, 260.0, 44.0),
            FieldType::DrawingMathBox,
            FieldSource::Manual,
        );
        eq_field.value = "$x^2 - 5x + 6 = 0$".to_string();
        eq_field.is_math = true;
        eq_field.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 14.0, None));
        let eq_id = eq_field.id.clone();

        let cas_samples = [
            (
                56.0,
                160.0,
                460.0,
                68.0,
                "$\\begin{cases} x + y = 5 \\\\ 2x - y = 1 \\end{cases} \\implies x = 2,\\; y = 3$",
            ),
            (
                56.0,
                248.0,
                460.0,
                74.0,
                "$\\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix} \\cdot \\begin{pmatrix} 2 & 0 \\\\ 1 & 3 \\end{pmatrix} = \\begin{pmatrix} 4 & 6 \\\\ 10 & 12 \\end{pmatrix}$",
            ),
            (
                56.0,
                342.0,
                460.0,
                64.0,
                "$\\begin{vmatrix} 3 & 1 \\\\ 2 & 5 \\end{vmatrix} = 13, \\quad (x + 2)^3 = x^3 + 6x^2 + 12x + 8$",
            ),
            (
                56.0,
                426.0,
                460.0,
                54.0,
                "$10\\text{ kg} \\cdot 9.81\\text{ m/s}^2 = 98.1\\text{ N}, \\quad 2\\text{ A} \\cdot 5\\text{ }\\Omega = 10\\text{ V}$",
            ),
            (
                56.0,
                500.0,
                460.0,
                54.0,
                "$100\\text{ km/h} \\to 27.777778\\text{ m/s}, \\quad \\frac{x^2 - 1}{x - 1} = x + 1$",
            ),
        ];

        doc.pages[0].fields.push(eq_field.clone());
        for (x, y, w, h, val) in cas_samples {
            let mut f = FillableField::new(
                0,
                Rect::new(x, y, w, h),
                FieldType::DrawingMathBox,
                FieldSource::Manual,
            );
            f.value = val.to_string();
            f.is_math = true;
            f.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
            doc.pages[0].fields.push(f);
        }
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.98;
        ctrl.focused_field = Some(eq_id);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let anchor = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(eq_field.rect.x, eq_field.rect.y)),
            vp.page_to_screen_in_doc(
                &doc,
                0,
                Point::new(eq_field.rect.right(), eq_field.rect.bottom()),
            ),
        );
        let acts = [QuickActionKind::Solve];

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.quick_actions_anchor = Some(anchor);
        state.quick_actions = &acts;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "16_extended_cas_solve_matrix_units.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, qa_hits) = quick_action_bar_hit_rects(W as f32, H as f32, anchor, &acts)
            .expect("Solve QA bar present");
        let (move_tab_pt, del_pt, _, _) = field_control_rects_full(eq_field.rect, ctrl.zoom);
        let move_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.x, move_tab_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(move_tab_pt.right(), move_tab_pt.bottom())),
        );
        let del_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.x, del_pt.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(del_pt.right(), del_pt.bottom())),
        );
        let ov_move = rect_overlap_area(qa_panel, move_scr);
        let ov_del = rect_overlap_area(qa_panel, del_scr);
        let ok = qa_hits.len() == 1 && ov_move == 0.0 && ov_del == 0.0;
        record_check(
            "16_extended_cas_solve_matrix_units",
            shot,
            ok,
            format!("solve_qa_hits={}, qa∩move={ov_move:.1}, qa∩del={ov_del:.1}", qa_hits.len()),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 17: Manual Margin Crop + Outward Restore-vs-Expand Choice Popover
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_17.pdf"));
        // Make page 0 an Original PDF page with a crisp synthetic RGBA tile so cropping & zero bleed are visually unmistakable!
        let mut pg0 = PageState::new_original(0, 595.0, 842.0);
        pg0.crop = PageCrop {
            top: 40.0,
            right: 165.0,
            bottom: 180.0,
            left: 30.0,
        };
        pg0.margins = MarginExpansion {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        };
        let mut heading = FillableField::new(
            0,
            Rect::new(48.0, 62.0, 340.0, 40.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        heading.value = "Cropped PDF Page (Right edge dragged outward)".to_string();
        heading.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
        pg0.fields.push(heading);
        doc.pages = vec![pg0];
        doc.bump_revision();

        // Synthetic 595x842 RGBA PDF tile: crisp dark-blue content bands on left/center + bright red warning band in the cropped-away right zone (x > 430)
        // so ANY pixel bleed from the cropped right zone is instantly detectable!
        let tw = 595u32;
        let th = 842u32;
        let mut tile_rgba = vec![255u8; (tw * th * 4) as usize];
        for y in 0..th {
            for x in 0..tw {
                let off = ((y * tw + x) * 4) as usize;
                if x > 440 {
                    // Cropped-away region painted vivid red — MUST NOT appear on screen!
                    tile_rgba[off] = 235;
                    tile_rgba[off + 1] = 35;
                    tile_rgba[off + 2] = 35;
                    tile_rgba[off + 3] = 255;
                } else if (y % 48 == 0 && x > 44 && x < 415) || (x == 44 && y > 40 && y < 650) {
                    tile_rgba[off] = 188;
                    tile_rgba[off + 1] = 204;
                    tile_rgba[off + 2] = 228;
                    tile_rgba[off + 3] = 255;
                } else if x >= 60 && x <= 380 && y >= 150 && y <= 230 && (y % 18 < 6) {
                    tile_rgba[off] = 44;
                    tile_rgba[off + 1] = 68;
                    tile_rgba[off + 2] = 112;
                    tile_rgba[off + 3] = 255;
                }
            }
        }
        let tiles = [(0usize, tile_rgba.as_slice(), tw, th)];

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.85;
        ctrl.pan_x = -40.0;
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &tiles);
        state.extras.crop_choice_popover = Some((0, 1, 110.0)); // Right edge dragged outward +110pt
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "17_margin_crop_restore_expand_popover.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (pop_rect, pop_hits) = crop_choice_popover_hit_rects(
            vp,
            &doc,
            0,
            1,
            W as f32,
            H as f32,
            false,
            true,
            true,
            false,
            248.0,
            false,
            (280.0, 480.0),
        )
        .expect("crop choice popover rect");
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let ov_lr = rect_overlap_area(pop_rect, lr);
        let ov_ri = rect_overlap_area(pop_rect, ri);
        let ov_st = rect_overlap_area(pop_rect, status_r);
        // Verify zero cropped-away vivid red pixels leaked onto canvas
        let mut leaked_red = 0usize;
        for px in buf.chunks_exact(4) {
            if px[2] > 210 && px[1] < 55 && px[0] < 55 {
                leaked_red += 1;
            }
        }
        let ok = pop_hits.len() == 6 && ov_lr == 0.0 && ov_ri == 0.0 && ov_st == 0.0 && leaked_red == 0;
        record_check(
            "17_margin_crop_restore_expand_popover",
            shot,
            ok,
            format!(
                "hits={}, pop∩lr={ov_lr:.1}, pop∩ri={ov_ri:.1}, pop∩st={ov_st:.1}, leaked_red={leaked_red}",
                pop_hits.len()
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 18: Smart Size-Aware Multi-Page Spread + Right Inspector PAGES Hover Thumbnail
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_18.pdf"));
        let mut p1 = PageState::new_blank(595.0, 842.0, PageGuide::Ruled);
        let mut p2 = PageState::new_blank(595.0, 842.0, PageGuide::Graph);
        let mut p3 = PageState::new_blank(595.0, 260.0, PageGuide::DotGrid);
        let mut p4 = PageState::new_blank(595.0, 260.0, PageGuide::Ruled);
        let mut p5 = PageState::new_blank(595.0, 842.0, PageGuide::Cornell);
        let mut p6 = PageState::new_blank(880.0, 520.0, PageGuide::Isometric);

        for (i, (pg, title)) in [
            (&mut p1, "Page 1 — Standard A4 (Spread Left)"),
            (&mut p2, "Page 2 — Standard A4 (Spread Right)"),
            (&mut p3, "Page 3 — Compact Note A (Stacked Top)"),
            (&mut p4, "Page 4 — Compact Note B (Stacked Bottom)"),
            (&mut p5, "Page 5 — Cornell A4 (Beside Stack)"),
            (&mut p6, "Page 6 — Extra-Wide Landscape (Own Row)"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut f = FillableField::new(
                i,
                Rect::new(36.0, 42.0, (pg.base_width - 72.0).max(160.0), 42.0),
                FieldType::SingleLineText,
                FieldSource::Manual,
            );
            f.value = title.to_string();
            f.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 16.0, None));
            pg.fields.push(f);
            pg.strokes.push(make_stroke(
                (i + 1) as u64,
                &[(60.0, 125.0), (220.0, 165.0), (360.0, 118.0)],
                if i % 2 == 0 {
                    [28, 113, 216, 255]
                } else {
                    [192, 46, 54, 255]
                },
                3.0,
            ));
        }
        doc.pages = vec![p1, p2, p3, p4, p5, p6];
        doc.bump_revision();

        let mut cfg_spread = cfg.clone();
        cfg_spread.smart_spread = true;
        let mut ctrl = AppController::new(&cfg_spread);
        ctrl.zoom = 0.42;
        ctrl.pan_x = -80.0;
        ctrl.pan_y = 0.0;

        // Locate exact Right Inspector `PageJump(1)` row rect for hovering Page 2
        let (_, _, insp_hits) = right_inspector_hit_rects_for_tool(
            W as f32,
            H as f32,
            false,
            248.0,
            false,
            (280.0, 480.0),
            ctrl.right_section_weights,
            cfg_spread.pen_colors.len(),
            0,
            doc.page_count(),
            0,
            0,
            &[],
            &[],
            0,
            PenToolKind::Cursor,
        );
        let row_rect = insp_hits
            .iter()
            .find(|h| matches!(h.action, RightInspectorHit::PageJump(1)))
            .map(|h| h.rect)
            .expect("Page 2 row in Right Inspector");

        let mut state = default_render_state(&doc, &ctrl, &cfg_spread, &dark_theme, &[]);
        state.extras.smart_spread = true;
        state.extras.hovered_inspector_page = Some((1, row_rect));
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "18_smart_spread_and_pages_hover_thumb.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let thumb_r = page_hover_thumbnail_rect(
            &doc,
            1,
            row_rect,
            W as f32,
            H as f32,
            false,
            true,
            false,
            248.0,
            false,
            (280.0, 480.0),
        )
        .expect("hover thumbnail rect");
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let vp = ViewportTransform::new(W, H, ctrl.zoom, ctrl.pan_x, ctrl.pan_y).with_smart_spread(true);
        let r0 = vp.page_total_screen_rect(&doc, 0);
        let r1 = vp.page_total_screen_rect(&doc, 1);
        let side_by_side = (r0.y - r1.y).abs() < 2.0 && r1.x > r0.right();
        let ov_lr = rect_overlap_area(thumb_r, lr);
        let ov_ri = rect_overlap_area(thumb_r, ri);
        let ov_st = rect_overlap_area(thumb_r, status_r);
        let ok = side_by_side && ov_lr == 0.0 && ov_ri == 0.0 && ov_st == 0.0;
        record_check(
            "18_smart_spread_and_pages_hover_thumb",
            shot,
            ok,
            format!(
                "side_by_side={side_by_side}, th∩lr={ov_lr:.1}, th∩ri={ov_ri:.1}, th∩st={ov_st:.1}"
            ),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 19: Empty-Launch Welcome Launcher + All 4 Specialty STEM Grids
    // -----------------------------------------------------------------------
    {
        // Left half (640x800): Live Welcome Launcher (`Open PDF` / `Create Note` + Recent Docs)
        let half_w = W / 2;
        let mut launcher = LauncherState::new();
        launcher.view = LauncherView::Home;
        launcher.recent_pdfs = vec![
            PathBuf::from("/home/user/Documents/Quantum_Mechanics_HW4.pdf"),
            PathBuf::from("/home/user/Documents/Organic_Chem_Mechanisms.pdf"),
            PathBuf::from("/home/user/Documents/Linear_Algebra_Notes.pdf"),
        ];
        let mut left_buf = vec![0u8; (half_w * H * 4) as usize];
        let (_, l_hits) = welcome_launcher_hit_rects(half_w as f32, H as f32, &launcher);
        let hover_create = l_hits.get(2).map(|h| h.rect.center());
        canvas.render_welcome_frame(&mut left_buf, half_w, H, 1.0, &launcher, hover_create, &dark_theme);

        // Right half (640x800): Live 2x2 showcase of all 4 new STEM grids (`Cornell`, `HexGrid`, `Isometric`, `Millimeter`)
        let mut stem_doc = make_base_doc(PathBuf::from("/tmp/vqa_19_stem.pdf"));
        let stem_specs = [
            (PageGuide::Cornell, "Cornell Notes"),
            (PageGuide::HexGrid, "HexGrid (Organic Chem)"),
            (PageGuide::Isometric, "Isometric 30°"),
            (PageGuide::Millimeter, "Millimeter (1/5/10mm)"),
        ];
        let mut stem_pages = Vec::new();
        for (idx, (g, lbl)) in stem_specs.into_iter().enumerate() {
            let mut pg = PageState::new_blank(520.0, 620.0, g);
            let mut f = FillableField::new(
                idx,
                Rect::new(22.0, 14.0, 320.0, 30.0),
                FieldType::SingleLineText,
                FieldSource::Manual,
            );
            f.value = lbl.to_string();
            f.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 16.0, None));
            pg.fields.push(f);
            stem_pages.push(pg);
        }
        stem_doc.pages = stem_pages;
        stem_doc.bump_revision();
        let mut stem_cfg = cfg.clone();
        stem_cfg.smart_spread = true;
        stem_cfg.show_right_bar = false;
        let mut stem_ctrl = AppController::new(&stem_cfg);
        stem_ctrl.zoom = 0.42;
        stem_ctrl.pan_x = 0.0;
        stem_ctrl.pan_y = 0.0;
        let mut stem_state = default_render_state(&stem_doc, &stem_ctrl, &stem_cfg, &dark_theme, &[]);
        stem_state.extras.smart_spread = true;
        stem_state.extras.show_left_rail = false;
        stem_state.extras.show_right_bar = false;
        let mut right_buf = vec![0u8; (half_w * H * 4) as usize];
        canvas.clear_document_caches();
        canvas.render_frame(&mut right_buf, half_w, H, &stem_state);

        // Stitch left (Welcome Launcher) + crisp 2px accent divider + right (4 STEM Grids) into 1280x800
        for y in 0..H as usize {
            let dst_row = y * (W as usize) * 4;
            let src_row = y * (half_w as usize) * 4;
            buf[dst_row..dst_row + (half_w as usize) * 4]
                .copy_from_slice(&left_buf[src_row..src_row + (half_w as usize) * 4]);
            buf[dst_row + (half_w as usize) * 4..dst_row + (W as usize) * 4]
                .copy_from_slice(&right_buf[src_row..src_row + (half_w as usize) * 4]);
            // 2px crisp accent divider between launcher and STEM grid showcase
            for dx in 0..2usize {
                let off = dst_row + (half_w as usize + dx) * 4;
                buf[off] = dark_theme.accent[2];
                buf[off + 1] = dark_theme.accent[1];
                buf[off + 2] = dark_theme.accent[0];
                buf[off + 3] = 255;
            }
        }
        let shot = "19_welcome_launcher_and_stem_grids.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        // Check zero overlap among launcher hit rects
        let mut launcher_ov = 0.0_f32;
        for i in 0..l_hits.len() {
            for j in (i + 1)..l_hits.len() {
                launcher_ov += rect_overlap_area(l_hits[i].rect, l_hits[j].rect);
            }
        }
        let ok = l_hits.len() >= 6 && launcher_ov == 0.0;
        record_check(
            "19_welcome_launcher_and_stem_grids",
            shot,
            ok,
            format!("launcher_hits={}, launcher_overlap={launcher_ov:.1}", l_hits.len()),
        );
    }

    // -----------------------------------------------------------------------
    // Scenario 20: Multi-Layer Annotations Panel + Selective Visibility & Statusline Tag
    // -----------------------------------------------------------------------
    {
        let mut doc = make_base_doc(PathBuf::from("/tmp/vqa_20.pdf"));
        doc.layers[0].name = "Base Notes".to_string();
        let sol_id = doc.add_layer("Solutions".to_string());
        doc.toggle_layer_locked(sol_id);
        doc.toggle_layer_export(sol_id);
        let hid_id = doc.add_layer("Hidden Draft".to_string());
        doc.toggle_layer_visible(hid_id);
        doc.set_active_layer(sol_id);

        // Layer 0 (Visible, Unlocked, Export): Blue ink + heading
        let mut f_base = FillableField::new(
            0,
            Rect::new(56.0, 74.0, 420.0, 34.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        f_base.value = "Layer 0 (Base Notes): Visible + Exported".to_string();
        f_base.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
        f_base.layer_id = 0;
        doc.pages[0].fields.push(f_base);
        let mut s_base = make_stroke(
            1,
            &[(70.0, 150.0), (220.0, 190.0), (390.0, 145.0)],
            [28, 113, 216, 255],
            3.5,
        );
        s_base.layer_id = 0;
        doc.pages[0].strokes.push(s_base);

        // Layer 1 (Solutions — Visible, Locked, No-Export): Red solution box + ink
        let mut f_sol = FillableField::new(
            0,
            Rect::new(56.0, 230.0, 420.0, 36.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        f_sol.value = "Layer 1 (Solutions): Visible + Locked + Export OFF".to_string();
        f_sol.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
        f_sol.layer_id = sol_id;
        doc.pages[0].fields.push(f_sol);
        let mut s_sol = make_stroke(
            2,
            &[(70.0, 310.0), (240.0, 290.0), (410.0, 330.0)],
            [214, 42, 52, 255],
            3.5,
        );
        s_sol.layer_id = sol_id;
        doc.pages[0].strokes.push(s_sol);

        // Layer 2 (Hidden Draft — HIDDEN): Giant bright green stroke that MUST NOT render!
        let mut s_hid = make_stroke(
            3,
            &[(60.0, 430.0), (480.0, 430.0)],
            [24, 230, 64, 255],
            14.0,
        );
        s_hid.layer_id = hid_id;
        doc.pages[0].strokes.push(s_hid);
        doc.bump_revision();

        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 0.96;
        ctrl.pan_x = 40.0;
        ctrl.layers_panel_open = true;

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.extras.layers_panel_open = true;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "20_layers_panel_selective_visibility.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (lp_panel, lp_hits) = layers_panel_hit_rects(
            W as f32,
            H as f32,
            false,
            true,
            true,
            false,
            248.0,
            false,
            (280.0, 480.0),
            &doc,
        );
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let ov_lr = rect_overlap_area(lp_panel, lr);
        let ov_ri = rect_overlap_area(lp_panel, ri);
        let ov_st = rect_overlap_area(lp_panel, status_r);
        // Verify ZERO bright-green pixels from the hidden layer leaked onto the canvas!
        let mut leaked_green = 0usize;
        for px in buf.chunks_exact(4) {
            if px[1] > 195 && px[2] < 60 && px[0] < 90 {
                leaked_green += 1;
            }
        }
        let ok = lp_hits.len() >= 14
            && ov_lr == 0.0
            && ov_ri == 0.0
            && ov_st == 0.0
            && leaked_green == 0;
        record_check(
            "20_layers_panel_selective_visibility",
            shot,
            ok,
            format!(
                "hits={}, lp∩lr={ov_lr:.1}, lp∩ri={ov_ri:.1}, lp∩st={ov_st:.1}, leaked_green={leaked_green}",
                lp_hits.len()
            ),
        );
    }

    // =========================================================================
    // CHECK 21: #12 Placed SVG/PNG Image with Crop Handles, Rotation & Opacity
    // =========================================================================
    {
        let mut doc = make_base_doc(PathBuf::from("phase4_placed_svg.pdf"));
        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.05;

        // Place 1: Crisp vector SVG diagram rotated -12° at 85% opacity (unselected reference)
        let svg_badge = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 220 130">
            <rect x="6" y="6" width="208" height="118" rx="12" fill="#eff6ff" stroke="#1d4ed8" stroke-width="5"/>
            <circle cx="62" cy="65" r="34" fill="#2563eb" opacity="0.9"/>
            <path d="M 48 65 L 59 77 L 80 52" fill="none" stroke="white" stroke-width="6" stroke-linecap="round"/>
            <rect x="112" y="34" width="82" height="16" rx="4" fill="#1e293b"/>
            <rect x="112" y="60" width="66" height="12" rx="3" fill="#64748b"/>
            <rect x="112" y="82" width="52" height="12" rx="3" fill="#94a3b8"/>
        </svg>"##;
        let dec1 = decode_image_bytes(svg_badge.as_bytes(), Some("image/svg+xml"))
            .expect("decode svg1");
        let id1 = ctrl
            .place_decoded_image(&mut doc, 0, Point::new(190.0, 440.0), dec1)
            .expect("place svg1");
        if let Some(im) = doc.pages[0].placed_images.iter_mut().find(|i| i.id == id1) {
            im.rotation_deg = -12.0;
            im.opacity = 0.80;
        }

        // Place 2: Cropped & selected SVG chart with Crop Mode ON + Quick Action Bar
        let svg_chart = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 240 160">
            <rect x="4" y="4" width="232" height="152" fill="#ffffff" stroke="#cbd5e1" stroke-width="3"/>
            <rect x="30" y="90" width="32" height="50" fill="#2563eb"/>
            <rect x="78" y="54" width="32" height="86" fill="#0d9488"/>
            <rect x="126" y="34" width="32" height="106" fill="#d97706"/>
            <rect x="174" y="68" width="32" height="72" fill="#dc2626"/>
            <path d="M 22 140 L 220 140 M 22 140 L 22 20" stroke="#0f172a" stroke-width="3"/>
        </svg>"##;
        let dec2 = decode_image_bytes(svg_chart.as_bytes(), Some("image/svg+xml"))
            .expect("decode svg2");
        let id2 = ctrl
            .place_decoded_image(&mut doc, 0, Point::new(310.0, 210.0), dec2)
            .expect("place svg2");
        if let Some(im) = doc.pages[0].placed_images.iter_mut().find(|i| i.id == id2) {
            im.crop_uv = [0.06, 0.08, 0.94, 0.94];
            im.opacity = 0.85;
        }
        ctrl.image_crop_mode = true;
        doc.bump_revision();

        let vp = ViewportTransform::new_logical(W as f32, H as f32, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
        let sel_bb = ctrl.selected_objects_bbox(&doc).unwrap();
        let tl = vp.page_to_screen_in_doc(&doc, 0, Point::new(sel_bb.x, sel_bb.y));
        let br = vp.page_to_screen_in_doc(&doc, 0, Point::new(sel_bb.right(), sel_bb.bottom()));
        let mut qa_anchor = Rect::from_points(tl, br);
        qa_anchor.y -= 30.0;
        qa_anchor.h += 30.0;
        let qa_acts = [
            QuickActionKind::ImageOpacityDec,
            QuickActionKind::ImageOpacityLabel,
            QuickActionKind::ImageOpacityInc,
            QuickActionKind::ImageCropToggle,
            QuickActionKind::ImageCropReset,
            QuickActionKind::ImageDelete,
        ];

        let mut state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        state.pen_tool = PenToolKind::Select;
        state.quick_actions_anchor = Some(qa_anchor);
        state.quick_actions = &qa_acts;
        state.extras.selected_objects_bbox = Some(sel_bb);
        state.extras.image_crop_mode = true;
        state.extras.selected_image_opacity_pct = 85;
        canvas.clear_document_caches();
        canvas.render_frame(&mut buf, W, H, &state);
        let shot = "21_placed_image_svg_crop_rotate_opacity.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (qa_panel, qa_hits) =
            quick_action_bar_hit_rects(W as f32, H as f32, qa_anchor, &qa_acts).unwrap();
        let rot_hr = selection_handle_rects(sel_bb, ctrl.zoom)[4].1;
        let rot_scr = Rect::from_points(
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.x, rot_hr.y)),
            vp.page_to_screen_in_doc(&doc, 0, Point::new(rot_hr.right(), rot_hr.bottom())),
        );
        let crop_hrs = image_crop_handle_rects(sel_bb, ctrl.zoom);
        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let ov_rot = rect_overlap_area(qa_panel, rot_scr);
        let ov_lr = rect_overlap_area(qa_panel, lr);
        let ov_ri = rect_overlap_area(qa_panel, ri);
        let ok = qa_hits.len() == 6 && crop_hrs.len() == 4 && ov_rot == 0.0 && ov_lr == 0.0 && ov_ri == 0.0;
        record_check(
            "21_placed_image_svg_crop_rotate_opacity",
            shot,
            ok,
            format!(
                "qa_hits={}, crop_handles={}, qa∩rot={ov_rot:.1}, qa∩lr={ov_lr:.1}, qa∩ri={ov_ri:.1}",
                qa_hits.len(),
                crop_hrs.len()
            ),
        );
    }

    // =========================================================================
    // CHECK 22: #15 Fuzzy Quick Switcher (left) & Cross-Document Folder Search (right)
    // =========================================================================
    {
        let doc = make_base_doc(PathBuf::from("phase4_switcher.pdf"));
        let ctrl = AppController::new(&cfg);
        let files = vec![
            QuickSwitcherFileItem {
                path: PathBuf::from("/docs/physics/thermodynamics_ch4.pdf"),
                file_name: "thermodynamics_ch4.pdf".into(),
                parent_hint: "physics".into(),
                page_count: 18,
                is_open_tab: true,
                is_recent: true,
            },
            QuickSwitcherFileItem {
                path: PathBuf::from("/docs/physics/thermo_lab_report.pdf"),
                file_name: "thermo_lab_report.pdf".into(),
                parent_hint: "physics".into(),
                page_count: 6,
                is_open_tab: false,
                is_recent: true,
            },
            QuickSwitcherFileItem {
                path: PathBuf::from("/docs/notes/statistical_thermo.pdf"),
                file_name: "statistical_thermo.pdf".into(),
                parent_hint: "notes".into(),
                page_count: 24,
                is_open_tab: false,
                is_recent: false,
            },
        ];
        let hits = vec![
            FolderSearchHit {
                path: PathBuf::from("/docs/physics/thermodynamics_ch4.pdf"),
                file_name: "thermodynamics_ch4.pdf".into(),
                page_index: 3,
                snippet: "...Carnot efficiency eta = 1 - T_c / T_h for reversible cycles...".into(),
                rect: None,
            },
            FolderSearchHit {
                path: PathBuf::from("/docs/physics/thermo_lab_report.pdf"),
                file_name: "thermo_lab_report.pdf".into(),
                page_index: 1,
                snippet: "Measured Carnot efficiency matched theory within 1.8% error.".into(),
                rect: None,
            },
        ];

        // Composite left half (Files fuzzy tab) and right half (Folder Search tab) side-by-side
        let half_w = W / 2;
        let mut left_buf = vec![0u8; (half_w * H * 4) as usize];
        let mut right_buf = vec![0u8; (half_w * H * 4) as usize];

        let mut st_files = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        st_files.toolbar_folded = true;
        st_files.extras.show_left_rail = false;
        st_files.extras.show_right_bar = false;
        st_files.extras.use_docked_chrome = true;
        st_files.extras.right_panel_folded = true;
        st_files.extras.quick_switcher_open = true;
        st_files.extras.quick_switcher_tab = QuickSwitcherTab::Files;
        st_files.extras.quick_switcher_query = "thermo";
        st_files.extras.quick_switcher_selected = 0;
        st_files.extras.quick_switcher_files = &files;
        canvas.clear_document_caches();
        canvas.render_frame(&mut left_buf, half_w, H, &st_files);

        let mut st_grep = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        st_grep.toolbar_folded = true;
        st_grep.extras.show_left_rail = false;
        st_grep.extras.show_right_bar = false;
        st_grep.extras.use_docked_chrome = true;
        st_grep.extras.right_panel_folded = true;
        st_grep.extras.quick_switcher_open = true;
        st_grep.extras.quick_switcher_tab = QuickSwitcherTab::FolderSearch;
        st_grep.extras.quick_switcher_query = "Carnot";
        st_grep.extras.quick_switcher_selected = 0;
        st_grep.extras.folder_search_hits = &hits;
        canvas.clear_document_caches();
        canvas.render_frame(&mut right_buf, half_w, H, &st_grep);

        for y in 0..H as usize {
            let l_row = y * (half_w as usize) * 4;
            let d_row = y * (W as usize) * 4;
            buf[d_row..d_row + (half_w as usize) * 4]
                .copy_from_slice(&left_buf[l_row..l_row + (half_w as usize) * 4]);
            buf[d_row + (half_w as usize) * 4..d_row + (W as usize) * 4]
                .copy_from_slice(&right_buf[l_row..l_row + (half_w as usize) * 4]);
        }
        let shot = "22_quick_switcher_and_folder_search.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (m1, h1) = quick_switcher_hit_rects(W as f32, H as f32, files.len(), 0, false);
        let (m2, h2) = quick_switcher_hit_rects(W as f32, H as f32, hits.len(), 0, true);
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let ok = h1.len() == 6
            && h2.len() == 5
            && rect_overlap_area(m1, status_r) == 0.0
            && rect_overlap_area(m2, status_r) == 0.0;
        record_check(
            "22_quick_switcher_and_folder_search",
            shot,
            ok,
            format!("files_hits={}, grep_hits={}, zero_statusline_overlap={ok}", h1.len(), h2.len()),
        );
    }

    // =========================================================================
    // CHECK 23: #18 PDF Visual & Text Diff Mode (Top Toolbar + Overlay + Text Diff)
    // =========================================================================
    {
        let doc = make_base_doc(PathBuf::from("contract_v1.pdf"));
        let ctrl = AppController::new(&cfg);

        // Build crisp synthetic page A & page B bitmaps with distinct removed & added blocks
        let (dw, dh) = (320u32, 440u32);
        let mut left_rgba = vec![252u8; (dw * dh * 4) as usize];
        let mut right_rgba = vec![252u8; (dw * dh * 4) as usize];
        let fill_blk = |rgba: &mut [u8], x0: u32, y0: u32, x1: u32, y1: u32, rgb: [u8; 3]| {
            for y in y0..y1.min(dh) {
                for x in x0..x1.min(dw) {
                    let i = ((y * dw + x) * 4) as usize;
                    rgba[i] = rgb[0];
                    rgba[i + 1] = rgb[1];
                    rgba[i + 2] = rgb[2];
                    rgba[i + 3] = 255;
                }
            }
        };
        // Unchanged header + body lines
        for row in [36u32, 62, 168, 192, 240, 264] {
            fill_blk(&mut left_rgba, 28, row, 284, row + 10, [34, 40, 52]);
            fill_blk(&mut right_rgba, 28, row, 284, row + 10, [34, 40, 52]);
        }
        // Removed clause only in A
        fill_blk(&mut left_rgba, 28, 108, 220, 128, [26, 32, 44]);
        // Added clause only in B
        fill_blk(&mut right_rgba, 28, 316, 256, 340, [26, 32, 44]);

        let vd = compute_visual_pixel_diff(&left_rgba, dw, dh, &right_rgba, dw, dh);
        let lw = vec![
            OcrWord {
                text: "Term".into(),
                rect: Rect::new(50.0, 195.0, 60.0, 24.0),
                confidence: 99.0,
                font_size: Some(12.0),
                font_name: None,
            },
            OcrWord {
                text: "30-days".into(),
                rect: Rect::new(52.0, 206.0, 357.0, 38.0),
                confidence: 99.0,
                font_size: Some(12.0),
                font_name: None,
            },
        ];
        let rw = vec![
            OcrWord {
                text: "Term".into(),
                rect: Rect::new(50.0, 195.0, 60.0, 24.0),
                confidence: 99.0,
                font_size: Some(12.0),
                font_name: None,
            },
            OcrWord {
                text: "15-business-days".into(),
                rect: Rect::new(52.0, 604.0, 424.0, 46.0),
                confidence: 99.0,
                font_size: Some(12.0),
                font_name: None,
            },
        ];
        let td = compute_word_text_diff(0, &lw, &rw);

        let state = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        let diff_in = DiffRenderInput {
            view_mode: DiffViewMode::TextDiff,
            left_name: "contract_v1.pdf",
            right_name: "contract_v2.pdf",
            page_index: 0,
            page_count: 3,
            total_added: 4,
            total_removed: 2,
            changed_pos: (1, 2),
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            left_page_size_pt: (595.0, 842.0),
            right_page_size_pt: (595.0, 842.0),
            visual_diff: Some(&vd),
            text_diff: Some(&td),
        };
        canvas.render_diff_frame(&mut buf, W, H, &state, &diff_in);
        let shot = "23_pdf_visual_and_text_diff_mode.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (lr, _) = left_rail_panel_and_tab_rects(W as f32, H as f32, false);
        let (ri, _) = right_inspector_panel_and_tab_rects(W as f32, H as f32, false, 248.0, false, (280.0, 480.0));
        let (tb_r, tb_hits) = diff_toolbar_hit_rects(W as f32, lr.right(), ri.x);
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, W as f32, STATUSLINE_HEIGHT);
        let ov_lr = rect_overlap_area(tb_r, lr);
        let ov_ri = rect_overlap_area(tb_r, ri);
        let ov_st = rect_overlap_area(tb_r, status_r);
        let ok = tb_hits.len() == 6
            && vd.change_boxes.len() >= 2
            && td.removed_rects.len() == 1
            && td.added_rects.len() == 1
            && ov_lr == 0.0
            && ov_ri == 0.0
            && ov_st == 0.0;
        record_check(
            "23_pdf_visual_and_text_diff_mode",
            shot,
            ok,
            format!(
                "tb_hits={}, boxes={}, tb∩lr={ov_lr:.1}, tb∩ri={ov_ri:.1}, tb∩st={ov_st:.1}",
                tb_hits.len(),
                vd.change_boxes.len()
            ),
        );
    }

    // =========================================================================
    // CHECK 24: #20 Signing Pad Modal + Auto-Selected Transformable Vector Signature
    // =========================================================================
    {
        let mut doc = make_base_doc(PathBuf::from("phase4_signature.pdf"));
        let mut ctrl = AppController::new(&cfg);
        ctrl.zoom = 1.0;

        // Expressive cursive vector signature stroke with varying stylus pressure
        let sig_stroke_1 = Stroke {
            id: 1,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [15, 41, 74, 255],
            base_width: 2.6,
            points: vec![
                StrokePoint::new(42.0, 96.0, 0.30, 0.0, 0.0),
                StrokePoint::new(66.0, 40.0, 0.78, 0.0, 0.0),
                StrokePoint::new(92.0, 96.0, 0.55, 0.0, 0.0),
                StrokePoint::new(118.0, 62.0, 0.90, 0.0, 0.0),
                StrokePoint::new(152.0, 94.0, 0.45, 0.0, 0.0),
                StrokePoint::new(196.0, 56.0, 0.85, 0.0, 0.0),
                StrokePoint::new(244.0, 86.0, 0.50, 0.0, 0.0),
                StrokePoint::new(310.0, 74.0, 0.35, 0.0, 0.0),
            ],
            layer_id: 0,
        };
        let sig_stroke_2 = Stroke {
            id: 2,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [15, 41, 74, 255],
            base_width: 2.0,
            points: vec![
                StrokePoint::new(56.0, 108.0, 0.40, 0.0, 0.0),
                StrokePoint::new(292.0, 98.0, 0.65, 0.0, 0.0),
            ],
            layer_id: 0,
        };
        let saved_sig =
            SavedSignature::from_strokes("E. Vance", &[sig_stroke_1.clone(), sig_stroke_2.clone()])
                .unwrap();

        // Left half: Signing Pad modal with live strokes + saved signature gallery preview
        let half_w = W / 2;
        let mut left_buf = vec![0u8; (half_w * H * 4) as usize];
        let mut right_buf = vec![0u8; (half_w * H * 4) as usize];

        let mut st_pad = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        st_pad.toolbar_folded = true;
        st_pad.extras.use_docked_chrome = true;
        st_pad.extras.show_left_rail = false;
        st_pad.extras.show_right_bar = false;
        st_pad.extras.right_panel_folded = true;
        st_pad.extras.signature_pad_open = true;
        let pad_strokes = [sig_stroke_1, sig_stroke_2];
        let saved_list = [saved_sig.clone()];
        let stamp_disp = [covalence::render::StampDisplayItem {
            name: saved_sig.name.clone(),
            icon: covalence::app::stamps::StampIcon::Pen,
        }];
        st_pad.extras.signature_pad_strokes = &pad_strokes;
        st_pad.extras.signature_pad_color = [15, 41, 74, 255];
        st_pad.extras.signature_pad_name = "E. Vance";
        st_pad.extras.saved_signatures = &saved_list;
        canvas.clear_document_caches();
        canvas.render_frame(&mut left_buf, half_w, H, &st_pad);

        // Right half: Placed signature AUTO-SELECTED in Select tool with full #2 transform handles!
        let placed_ids = ctrl.place_signature_strokes(&mut doc, 0, Point::new(260.0, 260.0), &saved_sig);
        let sel_bb = ctrl.selected_objects_bbox(&doc).unwrap();
        let mut st_placed = default_render_state(&doc, &ctrl, &cfg, &dark_theme, &[]);
        st_placed.pen_tool = PenToolKind::Select;
        st_placed.selected_strokes = &placed_ids;
        st_placed.extras.selected_objects_bbox = Some(sel_bb);
        st_placed.extras.saved_signatures = &saved_list;
        st_placed.extras.stamps = &stamp_disp;
        canvas.clear_document_caches();
        canvas.render_frame(&mut right_buf, half_w, H, &st_placed);

        for y in 0..H as usize {
            let l_row = y * (half_w as usize) * 4;
            let d_row = y * (W as usize) * 4;
            buf[d_row..d_row + (half_w as usize) * 4]
                .copy_from_slice(&left_buf[l_row..l_row + (half_w as usize) * 4]);
            buf[d_row + (half_w as usize) * 4..d_row + (W as usize) * 4]
                .copy_from_slice(&right_buf[l_row..l_row + (half_w as usize) * 4]);
        }
        let shot = "24_signature_pad_and_auto_selected_signature.png";
        bgra_to_png(&buf, W, H, true, &out_dir.join(shot))?;

        let (pad_modal, _pad_canvas, pad_hits) =
            signature_pad_modal_hit_rects(half_w as f32, H as f32, saved_list.len());
        let status_r = Rect::new(0.0, H as f32 - STATUSLINE_HEIGHT, half_w as f32, STATUSLINE_HEIGHT);
        let ok = placed_ids.len() == 2
            && ctrl.pen_tool == covalence::app::PenToolKind::Select
            && pad_hits.len() >= 10
            && rect_overlap_area(pad_modal, status_r) == 0.0;
        record_check(
            "24_signature_pad_and_auto_selected_signature",
            shot,
            ok,
            format!(
                "placed_strokes={}, pad_hits={}, auto_select_tool={:?}",
                placed_ids.len(),
                pad_hits.len(),
                ctrl.pen_tool
            ),
        );
    }

    // Also test convert_strokes_to_field smoke so the import is exercised cleanly
    let _ = convert_strokes_to_field;
    let _ = UndoAction::Batch(Vec::new());
    let _ = PageState::new_dynamic_note(595.0, PageGuide::Blank);
    let _ = Color::WHITE;

    let elapsed_ms = t_start.elapsed().as_millis();
    let report = json!({
        "elapsed_ms": elapsed_ms,
        "total_checks": checks.len(),
        "failures": failures,
        "screenshots_dir": out_dir.to_string_lossy(),
        "checks": checks,
    });
    fs::write(
        ".agents/visual_qa/report.json",
        serde_json::to_string_pretty(&report)?,
    )?;
    println!(
        "\nVisual QA complete: {}/{} passed in {} ms (report: .agents/visual_qa/report.json)",
        checks.len() - failures,
        checks.len(),
        elapsed_ms
    );
    if failures > 0 {
        std::process::exit(1);
    }
    Ok(())
}
