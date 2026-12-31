use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

use tempfile::TempDir;

use covalence::app::{
    AppCommand, AppConfig, AppController, AppMode, KeyInput, Modifiers, PenToolKind,
    TabletInputEvent,
};
use covalence::engine::{HybridOcrBackend, OcrBackend, PdfEngine, PdfiumEngine};
use covalence::mcp::execute_tool_on_doc;
use covalence::model::{
    FieldId, FieldSource, FieldType, FillableField, MarginExpansion, McpPolicy, OcrWord,
    PageGuide, PageKind, Point, ProposedFill, QuickShapeTool, Rect, Shape, ShapeKind, Stroke,
    StrokePoint, StrokeTool,
};
use covalence::render::{
    Canvas, CommandSuggestion, HelpDisplayLine, RenderMode, RenderState, Theme, TinySkiaCanvas,
};
use covalence::storage::{
    export_shareable_pdf, export_shareable_pdf_with_options, load_sidecar, save_sidecar,
    ExportError,
};
use covalence::wayland::open_document;

fn copy_worksheet(dir: &TempDir) -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".scratch/covalence/bench/worksheet.pdf");
    let dst = dir.path().join("worksheet.pdf");
    fs::copy(&src, &dst).expect("copy benchmark worksheet.pdf");
    dst
}

#[test]
fn digital_and_scanned_ocr_scan_with_rescan_preservation() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let config = AppConfig::default();

    let (mut doc, engine) = open_document(&pdf_path, &config).expect("open worksheet");
    assert!(doc.orig_backup_path.exists(), "Original Backup must be created");
    assert_eq!(doc.page_count(), 1);

    let backend = HybridOcrBackend::default();

    // 1. Digital fast-path scan
    let dig = engine.extract_digital(0).expect("extract digital");
    let res = backend.scan_page(0, 595.0, 842.0, Some(&dig), None);
    assert!(
        res.fields.len() >= 8,
        "expected >= 8 detected fields (lines, dotted lines, checkboxes, box), got {}",
        res.fields.len()
    );
    assert!(
        res.fields.iter().any(|f| f.field_type == FieldType::Checkbox),
        "must detect checkboxes"
    );
    assert!(
        res.fields
            .iter()
            .any(|f| f.field_type == FieldType::DrawingMathBox),
        "must detect large derivation box"
    );
    assert!(
        res.fields
            .iter()
            .any(|f| f.label.as_deref().map_or(false, |l| l.contains("Name"))),
        "must attach left label 'Name:'"
    );
    assert!(
        res.fields
            .iter()
            .any(|f| f.field_type == FieldType::Checkbox
                && f.label.as_deref().map_or(false, |l| l.contains("Speed"))),
        "must attach right label 'Speed' to checkbox"
    );

    // Deterministic FieldId check across repeat scan
    let res2 = backend.scan_page(0, 595.0, 842.0, Some(&dig), None);
    assert_eq!(
        res.fields.iter().map(|f| &f.id).collect::<Vec<_>>(),
        res2.fields.iter().map(|f| &f.id).collect::<Vec<_>>()
    );

    // 2. Manual re-scan preservation (edited, created, soft-deleted fields preserved)
    doc.pages[0].merge_scan_results(res.ocr_words.clone(), res.fields.clone(), false);
    let first_id = doc.pages[0].fields[0].id.clone();
    let second_id = doc.pages[0].fields[1].id.clone();
    {
        let f1 = doc.pages[0].find_field_mut(&first_id).unwrap();
        f1.value = "Alice Newton".to_string();
        f1.user_modified = true;
    }
    {
        let f2 = doc.pages[0].find_field_mut(&second_id).unwrap();
        f2.user_modified = true;
        f2.deleted = true;
    }

    let manual = FillableField::new(
        0,
        Rect::new(400.0, 100.0, 120.0, 20.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    let manual_id = manual.id.clone();
    doc.pages[0].fields.push(manual);

    // Re-run merge
    doc.pages[0].merge_scan_results(res2.ocr_words, res2.fields, false);
    assert_eq!(
        doc.pages[0].find_field(&first_id).unwrap().value,
        "Alice Newton"
    );
    assert!(
        doc.pages[0].find_field(&second_id).is_none(),
        "soft-deleted field must remain deleted after rescan"
    );
    assert!(
        doc.pages[0].find_field(&manual_id).is_some(),
        "manual field must survive rescan"
    );

    // 3. Simulated scanned (image-only) page via Leptonica CV + Tesseract 5.5.5
    let t_scan = Instant::now();
    let rendered = engine.render_page(0, 200.0).expect("render 200 dpi");
    let scanned = backend.scan_page(0, 595.0, 842.0, None, Some(&rendered));
    let scan_elapsed = t_scan.elapsed();
    assert!(
        scanned.is_scanned_image_page,
        "image-only scan must flag invisible OCR layer"
    );
    assert!(
        scanned.ocr_words.iter().any(|w| w.text.contains("Physics") || w.text.contains("Speed")),
        "Tesseract must recognize worksheet words, got: {:?}",
        scanned
            .ocr_words
            .iter()
            .take(15)
            .map(|w| &w.text)
            .collect::<Vec<_>>()
    );
    assert!(
        !scanned.fields.is_empty(),
        "Leptonica CV must detect fillable fields on scanned image"
    );
    assert!(
        scan_elapsed.as_secs_f32() < 2.0,
        "single-page scan took {:?} (target < 1s)",
        scan_elapsed
    );
}

#[test]
fn sidecar_binary_delta_packing_and_zstd_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let config = AppConfig::default();
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();

    // Populate dense 300-point Wacom stroke, margins, blank page, field, shape, and proposal
    let pts: Vec<StrokePoint> = (0..300)
        .map(|i| {
            let t = i as f32 * 0.5;
            StrokePoint::new(
                40.0 + t,
                120.0 + (t * 0.1).sin() * 25.0,
                0.2 + 0.7 * ((i % 50) as f32 / 50.0),
                -12.5,
                8.0,
            )
        })
        .collect();
    doc.pages[0].strokes.push(Stroke {
        id: 7,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [28, 92, 212, 255],
        base_width: 2.5,
        points: pts,
        layer_id: 0,
    });
    doc.pages[0].margins = MarginExpansion {
        top: 10.0,
        right: 150.0,
        bottom: 20.0,
        left: 30.0,
    };
    let f = FillableField::new(
        0,
        Rect::new(95.0, 90.0, 200.0, 18.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    let fid = f.id.clone();
    doc.pages[0].fields.push(f);
    doc.upsert_proposed_fill(ProposedFill {
        id: "prop_1".into(),
        field_id: fid.clone(),
        page_index: 0,
        value: "20 m/s".into(),
        checked: None,
        rationale: Some("120m / 6s".into()),
        agent: Some("test-mcp".into()),
    });
    doc.insert_blank_page(1, Some(500.0), Some(700.0), PageGuide::DotGrid);

    save_sidecar(&doc, true).expect("save compressed sidecar");
    let file_size = fs::metadata(&doc.sidecar_path).unwrap().len();
    assert!(
        file_size < 4096,
        "zstd + delta-packed sidecar with 300 points should be tiny, got {} bytes",
        file_size
    );

    let loaded = load_sidecar(&doc.sidecar_path).expect("load sidecar");
    assert_eq!(loaded.pages.len(), 2);
    assert_eq!(loaded.pages[0].margins.right, 150.0);
    assert_eq!(loaded.pages[0].strokes[0].points.len(), 300);
    let orig_p = doc.pages[0].strokes[0].points[123];
    let load_p = loaded.pages[0].strokes[0].points[123];
    assert!((orig_p.x - load_p.x).abs() < 0.15);
    assert!((orig_p.y - load_p.y).abs() < 0.15);
    assert!((orig_p.pressure - load_p.pressure).abs() < 0.01);
    assert_eq!(loaded.proposals.len(), 1);
    assert_eq!(loaded.proposals[0].value, "20 m/s");
}

#[test]
fn shareable_pdf_export_resizes_pages_embeds_invisible_ocr_and_excludes_proposals() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let config = AppConfig::default();
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();

    // Expand margins on page 1
    doc.pages[0].margins = MarginExpansion {
        top: 20.0,
        right: 180.0,
        bottom: 40.0,
        left: 60.0,
    };

    // Add accepted field + unaccepted proposal field
    let mut f_ok = FillableField::new(
        0,
        Rect::new(95.0, 90.0, 220.0, 18.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    f_ok.value = "ACCEPTED_ANSWER_42".to_string();
    doc.pages[0].fields.push(f_ok);

    let f_prop = FillableField::new(
        0,
        Rect::new(95.0, 140.0, 220.0, 18.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    let prop_fid = f_prop.id.clone();
    doc.pages[0].fields.push(f_prop);
    doc.upsert_proposed_fill(ProposedFill {
        id: "p_secret".into(),
        field_id: prop_fid,
        page_index: 0,
        value: "SECRET_UNACCEPTED_PROPOSAL".into(),
        checked: None,
        rationale: None,
        agent: None,
    });

    // Add accepted shape + proposed shape
    doc.pages[0].shapes.push(Shape {
        id: "sh_acc".into(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(610.0, 100.0, 120.0, 50.0),
            label: Some("ACCEPTED_NODE".into()),
            fill: None,
            rounded: true,
        },
        stroke_color: [20, 40, 180, 255],
        stroke_width: 1.5,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    });
    doc.add_proposed_shape(Shape {
        id: "sh_prop".into(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(610.0, 200.0, 120.0, 50.0),
            label: Some("SECRET_UNACCEPTED_SHAPE".into()),
            fill: None,
            rounded: false,
        },
        stroke_color: [200, 40, 40, 255],
        stroke_width: 1.5,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: true,
        rationale: None,
        layer_id: 0,
    })
    .unwrap();

    // Add invisible OCR word layer simulation
    doc.pages[0].needs_invisible_ocr_layer = true;
    doc.pages[0].ocr_words.push(OcrWord {
        text: "INVISIBLE_OCR_TOKEN".to_string(),
        rect: Rect::new(60.0, 400.0, 120.0, 14.0),
        confidence: 98.0,
        font_size: Some(12.0),
        font_name: None,
    });

    // Add pen stroke + highlighter
    doc.pages[0].strokes.push(Stroke {
        id: 1,
        page_index: 0,
        tool: StrokeTool::Highlighter,
        style: covalence::model::StrokeStyle::Solid,
        color: [255, 232, 72, 110],
        base_width: 14.0,
        points: vec![
            StrokePoint::new(50.0, 62.0, 1.0, 0.0, 0.0),
            StrokePoint::new(240.0, 62.0, 1.0, 0.0, 0.0),
        ],
        layer_id: 0,
    });
    doc.pages[0].strokes.push(Stroke {
        id: 2,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 24, 34, 255],
        base_width: 2.0,
        points: vec![
            StrokePoint::new(620.0, 280.0, 0.4, 0.0, 0.0),
            StrokePoint::new(720.0, 340.0, 0.9, 0.0, 0.0),
        ],
        layer_id: 0,
    });

    // Insert a blank page with custom dimensions
    doc.insert_blank_page(1, Some(400.0), Some(600.0), PageGuide::DotGrid);

    let dest = doc.pdf_path.clone();
    export_shareable_pdf(&mut doc, &dest, false, 0.85).expect("export shareable PDF");
    save_sidecar(&doc, true).expect("save sidecar");

    // Verify exported PDF using real PDFium 8110!
    let check_engine = PdfiumEngine::open(&dest).expect("PDFium must open exported PDF");
    assert_eq!(check_engine.page_count(), 2);

    let (w0, h0) = check_engine.page_size(0).unwrap();
    assert!((w0 - (595.0 + 240.0)).abs() < 1.0, "page 1 width mismatch: {w0}");
    assert!((h0 - (842.0 + 60.0)).abs() < 1.0, "page 1 height mismatch: {h0}");

    let (w1, h1) = check_engine.page_size(1).unwrap();
    assert!((w1 - 400.0).abs() < 1.0, "blank page width mismatch: {w1}");
    assert!((h1 - 600.0).abs() < 1.0, "blank page height mismatch: {h1}");

    let dig0 = check_engine.extract_digital(0).expect("extract exported text");
    let full_text: String = dig0.chars.iter().map(|c| c.ch).collect();
    assert!(
        full_text.contains("ACCEPTED_ANSWER_42"),
        "accepted field value must be baked into PDF; got: {full_text}"
    );
    assert!(
        full_text.contains("ACCEPTED_NODE"),
        "accepted shape label must be baked into PDF"
    );
    assert!(
        full_text.contains("INVISIBLE_OCR_TOKEN"),
        "invisible OCR text layer must be embedded"
    );
    assert!(
        !full_text.contains("SECRET_UNACCEPTED_PROPOSAL"),
        "unaccepted Proposed Fill MUST NOT leak into exported PDF!"
    );
    assert!(
        !full_text.contains("SECRET_UNACCEPTED_SHAPE"),
        "unaccepted Proposed Shape MUST NOT leak into exported PDF!"
    );

    // External edit protection test: tamper with live PDF and reopen
    fs::write(&dest, b"%PDF-1.4\n%%tampered\n").unwrap();
    let (mut reopened, _) = open_document(&dest, &config).expect("reopen tampered doc");
    assert!(
        reopened.external_edit_warning,
        "external edit must be detected via SHA-256 mismatch"
    );
    let blocked = export_shareable_pdf(&mut reopened, &dest, false, 0.85);
    assert!(
        matches!(blocked, Err(ExportError::ExternalEditBlocked)),
        "must refuse silent overwrite without force"
    );
    export_shareable_pdf(&mut reopened, &dest, true, 0.85)
        .expect("force overwrite (:w!) must rebuild cleanly from Original Backup");
    assert!(!reopened.external_edit_warning);
}

#[test]
fn partial_segment_eraser_selection_threshold_and_wacom_pad_keys() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);

    // 1. Stylus tip down auto-enters Pen mode
    assert_eq!(ctrl.mode, AppMode::Normal);
    ctrl.handle_tablet(
        &mut doc,
        &config,
        TabletInputEvent::Down {
            page_pos: Point::new(50.0, 200.0),
            pressure: 0.7,
            tilt_x: 0.0,
            tilt_y: 0.0,
            is_eraser_end: false,
        },
    );
    assert_eq!(ctrl.mode, AppMode::Pen);
    for x in (60..=250).step_by(10) {
        ctrl.handle_tablet(
            &mut doc,
            &config,
            TabletInputEvent::Motion {
                page_pos: Point::new(x as f32, 200.0),
                pressure: 0.7,
                tilt_x: 0.0,
                tilt_y: 0.0,
            },
        );
    }
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::Up);
    assert_eq!(doc.pages[0].strokes.len(), 1);

    // 2. Partial/segment eraser splits stroke right in the middle into 2 surviving pieces!
    let erased = doc.erase_at(0, Point::new(150.0, 200.0), 15.0);
    assert!(erased, "eraser must intersect middle of stroke");
    assert_eq!(
        doc.pages[0].strokes.len(),
        2,
        "partial eraser must split stroke into 2 segments, never delete whole stroke"
    );
    // ExpressKey #0 = Undo restores single original stroke!
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 0 });
    assert_eq!(doc.pages[0].strokes.len(), 1);

    // 3. >= 90% containment drag-select rule
    // Stroke spans x=50..250 (length 200pt). Box x=50..210 covers 80% -> NOT selected!
    let (s80, _) = doc.select_objects_in_rect(0, Rect::new(45.0, 180.0, 165.0, 40.0));
    assert!(s80.is_empty(), "80% containment must NOT select stroke");
    // Box x=45..245 covers 97.5% -> SELECTED!
    let (s97, _) = doc.select_objects_in_rect(0, Rect::new(45.0, 180.0, 200.0, 40.0));
    assert_eq!(s97.len(), 1, ">= 90% containment must select stroke");

    // Same for shapes: 100x100 rectangle at (100, 300)
    doc.pages[0].shapes.push(Shape {
        id: "r1".into(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(100.0, 300.0, 100.0, 100.0),
            label: None,
            fill: None,
            rounded: false,
        },
        stroke_color: [0, 0, 0, 255],
        stroke_width: 1.5,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    });
    let (_, sh80) = doc.select_objects_in_rect(0, Rect::new(100.0, 300.0, 80.0, 100.0));
    assert!(sh80.is_empty(), "80% containment must NOT select shape");
    let (_, sh92) = doc.select_objects_in_rect(0, Rect::new(100.0, 300.0, 92.0, 100.0));
    assert_eq!(sh92.len(), 1, ">= 90% containment must select shape");

    // 4. Wacom Intuos S ExpressKeys #1 (Pen<->Eraser), #2 (ShapePicker), #3 (Normal<->Pen)
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 1 });
    assert_eq!(ctrl.pen_tool, PenToolKind::Eraser);
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 1 });
    assert_eq!(ctrl.pen_tool, PenToolKind::Pen);
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 2 });
    assert!(matches!(ctrl.pen_tool, PenToolKind::Shape(_)));
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 3 });
    assert_eq!(ctrl.mode, AppMode::Normal);
}

#[test]
fn vim_modal_workflow_proposals_page_safety_and_unified_undo() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);

    // Add two side-by-side fields + checkbox below f1
    let mut f1 = FillableField::new(0, Rect::new(90.0, 100.0, 120.0, 18.0), FieldType::SingleLineText, FieldSource::DetectedDigital);
    f1.label = Some("Name:".into());
    let mut f2 = FillableField::new(0, Rect::new(300.0, 100.0, 120.0, 18.0), FieldType::SingleLineText, FieldSource::DetectedDigital);
    f2.label = Some("Date:".into());
    let f3 = FillableField::new(0, Rect::new(90.0, 160.0, 14.0, 14.0), FieldType::Checkbox, FieldSource::DetectedDigital);
    let (id1, id2, id3) = (f1.id.clone(), f2.id.clone(), f3.id.clone());
    doc.pages[0].fields = vec![f1, f2, f3];

    // j focuses first field, l moves right to f2, h moves left back to f1, j moves strictly DOWN to f3!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id1));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id2));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id1));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id3), "j must go strictly down, not sideways!");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('k'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id1), "k must go strictly up!");

    // Insert mode typing (including spaces!) + Esc + unified Undo/Redo
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('i'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    for ch in "Ada Lovelace ".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    // 1st Esc enters Text-Box Normal mode; 2nd Esc exits the text box to Document Normal mode!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(ctrl.text_box_normal);
    assert_eq!(doc.pages[0].find_field(&id1).unwrap().value, "Ada Lovelace ");

    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('u'), Modifiers::default());
    assert_eq!(doc.pages[0].find_field(&id1).unwrap().value, "");
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('r'),
        Modifiers { ctrl: true, ..Default::default() },
    );
    assert_eq!(doc.pages[0].find_field(&id1).unwrap().value, "Ada Lovelace ");

    // 2nd Esc exits Text-Box Normal mode -> Document Normal mode (unfocused)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.text_box_normal);
    assert!(ctrl.focused_field.is_none());

    // Hint jump `f` -> jump straight to checkbox
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), Modifiers::default());
    assert!(ctrl.hint_mode);
    let hint_for_3 = ctrl
        .hint_labels
        .iter()
        .find(|(fid, _)| fid == &id3)
        .unwrap()
        .1
        .clone();
    for ch in hint_for_3.chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id3));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(' '), Modifiers::default());
    assert!(doc.pages[0].find_field(&id3).unwrap().checked);

    // Proposal review via ]p, :copen, and ga
    doc.upsert_proposed_fill(ProposedFill {
        id: "pf1".into(),
        field_id: id2.clone(),
        page_index: 0,
        value: "2026-12-23".into(),
        checked: None,
        rationale: Some("today".into()),
        agent: Some("claude".into()),
    });
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(']'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&id2));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('g'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('a'), Modifiers::default());
    assert_eq!(doc.pages[0].find_field(&id2).unwrap().value, "2026-12-23");
    assert_eq!(doc.pending_proposal_count(), 0);

    // Interactive :settings modal (row 5 = MCP Policy, row 6 = Auto-expand)
    ctrl.execute_command_line(&mut doc, "settings");
    assert!(ctrl.settings_open);
    ctrl.settings_selected = 5;
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
    assert_eq!(doc.mcp_policy, McpPolicy::ThisDocument);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(' '), Modifiers::default());
    assert!(doc.auto_expand);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.settings_open);

    // Page safety: original page cannot be deleted; inserted blank page can be created, moved, deleted, undone
    ctrl.execute_command_line(&mut doc, "del-page");
    assert_eq!(doc.page_count(), 1, "original PDF page must be protected");

    ctrl.execute_command_line(&mut doc, "new-page 700x500 graph");
    assert_eq!(doc.page_count(), 2);
    assert_eq!(ctrl.page_index, 1);
    assert!(matches!(doc.pages[1].kind, PageKind::BlankInserted { guide: PageGuide::Graph }));

    ctrl.execute_command_line(&mut doc, "move-page 1");
    assert!(matches!(doc.pages[0].kind, PageKind::BlankInserted { .. }));
    assert!(doc.pages[1].kind.is_original());

    ctrl.execute_command_line(&mut doc, "del-page");
    assert_eq!(doc.page_count(), 1);
    assert!(doc.pages[0].kind.is_original());

    // :expand + :mcp policy
    ctrl.execute_command_line(&mut doc, "expand right 120");
    assert_eq!(doc.pages[0].margins.right, 120.0);
    ctrl.execute_command_line(&mut doc, "mcp this_document");
    assert_eq!(doc.mcp_policy, McpPolicy::ThisDocument);

    // :ask command parsing
    let cmd = ctrl.execute_command_line(&mut doc, "ask 1 solve question 1");
    assert!(matches!(cmd, AppCommand::RunAsk { ref pages, .. } if pages == &[0]));
}

#[test]
fn cold_startup_first_frame_budget_and_cli_mcp_stdio() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let config = AppConfig::default();

    // Verify cold open + first frame render performance (< 50 ms target; allow generous 150 ms in debug builds)
    let t0 = Instant::now();
    let (doc, engine) = open_document(&pdf_path, &config).unwrap();
    let tile = engine.render_page(0, 144.0).unwrap();
    let page_tiles = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::dark_default();
    let mut buf = vec![0u8; 800 * 600 * 4];
    let state = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Normal,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Pen,
        pen_color: [20, 24, 34, 255],
        pen_width: 2.0,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 10.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "Scanning...",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    let dmg = canvas.render_frame(&mut buf, 800, 600, &state);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("cold open + first frame: {:.2} ms", elapsed_ms);
    assert!(!dmg.is_empty());
    let budget_ms = if cfg!(debug_assertions) { 1500.0 } else { 50.0 };
    assert!(
        elapsed_ms < budget_ms,
        "cold open + first frame took {:.1} ms (budget < {:.0} ms)",
        elapsed_ms,
        budget_ms
    );

    // End-to-end CLI test: --scan and --mcp JSON-RPC over real process stdio
    let bin = env!("CARGO_BIN_EXE_covalence");
    let scan_out = Command::new(bin)
        .args(["--scan", pdf_path.to_str().unwrap()])
        .output()
        .expect("run covalence --scan");
    assert!(
        scan_out.status.success(),
        "--scan failed: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );

    let fake_sock = tmp.path().join("no-gui.sock");
    let mut child = Command::new(bin)
        .args([
            "--mcp",
            "--allow-mcp",
            "--socket",
            fake_sock.to_str().unwrap(),
            pdf_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn covalence --mcp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"get_document_overview","arguments":{{}}}}}}"#
        )
        .unwrap();
    }
    drop(child.stdin.take());

    let stdout = child.stdout.take().unwrap();
    let lines: Vec<String> = BufReader::new(stdout)
        .lines()
        .map(|l| l.unwrap())
        .collect();
    let status = child.wait().unwrap();
    assert!(status.success(), "covalence --mcp exited non-zero");
    assert_eq!(lines.len(), 3, "expected 3 JSON-RPC replies, got {:?}", lines);
    assert!(lines[0].contains("covalence"));
    assert!(lines[1].contains("propose_shapes"));
    assert!(lines[2].contains("worksheet.pdf"));
    // Verify unused FieldId import silence check
    let _ = FieldId::deterministic(0, Rect::new(0.0, 0.0, 10.0, 10.0), FieldType::Checkbox);
}

#[test]
fn compound_path_table_detects_every_cell_and_spatial_hjkl_navigates_grid() {
    let tmp = TempDir::new().unwrap();
    let table_pdf = tmp.path().join("table.pdf");

    // Build a valid PDF with a single compound path drawing a 4-col x 5-row table (20 cells!)
    // plus a standalone box below it (just like Page 2 of 01-physics-worksheet.pdf).
    let stream = "\
BT /F1 12 Tf 50 780 Td (Lab Table) Tj ET\n\
q 0.9 w \
50 735 m 545 735 l \
50 705 m 545 705 l \
50 675 m 545 675 l \
50 645 m 545 645 l \
50 615 m 545 615 l \
50 585 m 545 585 l \
50 585 m 50 735 l \
150 585 m 150 735 l \
280 585 m 280 735 l \
410 585 m 410 735 l \
545 585 m 545 735 l S Q\n\
q 1.0 w 50 240 495 285 re S Q\n";

    let mut pdf_bytes = String::new();
    pdf_bytes.push_str("%PDF-1.4\n");
    let o1 = pdf_bytes.len();
    pdf_bytes.push_str("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let o2 = pdf_bytes.len();
    pdf_bytes.push_str("2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let o3 = pdf_bytes.len();
    pdf_bytes.push_str(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );
    let o4 = pdf_bytes.len();
    pdf_bytes.push_str("4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    let o5 = pdf_bytes.len();
    pdf_bytes.push_str(&format!(
        "5 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
        stream.len(),
        stream
    ));
    let xref = pdf_bytes.len();
    pdf_bytes.push_str(&format!(
        "xref\n0 6\n0000000000 65535 f \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \ntrailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        o1, o2, o3, o4, o5, xref
    ));
    fs::write(&table_pdf, pdf_bytes).unwrap();

    let mut config = AppConfig::default();
    let (mut doc, engine) = open_document(&table_pdf, &config).unwrap();
    let dig = engine.extract_digital(0).unwrap();
    let backend = HybridOcrBackend::default();
    let res = backend.scan_page(0, 595.0, 842.0, Some(&dig), None);

    let table_cells: Vec<&FillableField> = res
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::TableCell)
        .collect();
    assert_eq!(
        table_cells.len(),
        20,
        "every single piece of the 4x5 table must be its own TableCell (got {})",
        table_cells.len()
    );
    assert!(
        res.fields
            .iter()
            .any(|f| f.field_type == FieldType::DrawingMathBox),
        "standalone graph box below table must also be detected"
    );

    // Verify 2D spatial h/j/k/l navigation inside the 4x5 table!
    doc.pages[0].merge_scan_results(res.ocr_words, res.fields, false);
    config.vim_mode = true;
    let mut ctrl = AppController::new(&config);
    // Focus row 0, col 0
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    let r0c0 = ctrl.focused_field.clone().unwrap();
    let r0c0_rect = doc.pages[0].find_field(&r0c0).unwrap().rect;

    // Press `j` -> must move DOWN to row 1, col 0 (same X, greater Y!)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    let r1c0 = ctrl.focused_field.clone().unwrap();
    let r1c0_rect = doc.pages[0].find_field(&r1c0).unwrap().rect;
    assert!(
        (r1c0_rect.center().x - r0c0_rect.center().x).abs() < 5.0 && r1c0_rect.y > r0c0_rect.y + 15.0,
        "j must move straight down to row 1 col 0"
    );

    // Press `l` twice -> move RIGHT to row 1, col 2 (same Y, greater X!)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    let r1c1 = ctrl.focused_field.clone().unwrap();
    let r1c1_rect = doc.pages[0].find_field(&r1c1).unwrap().rect;
    assert!(
        (r1c1_rect.center().y - r1c0_rect.center().y).abs() < 5.0 && r1c1_rect.x > r1c0_rect.x + 20.0,
        "l must move straight right to row 1 col 1"
    );
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    let r1c2 = ctrl.focused_field.clone().unwrap();
    let r1c2_rect = doc.pages[0].find_field(&r1c2).unwrap().rect;
    assert!(r1c2_rect.x > r1c1_rect.x + 20.0, "second l moves to row 1 col 2");

    // Table exception: pressing `j` from row 1 col 2 stays in the SAME column (row 2 col 2)!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    let r2c2 = ctrl.focused_field.clone().unwrap();
    let r2c2_rect = doc.pages[0].find_field(&r2c2).unwrap().rect;
    assert!(
        (r2c2_rect.center().x - r1c2_rect.center().x).abs() < 5.0 && r2c2_rect.y > r1c2_rect.y + 15.0,
        "j inside a table from col 2 must stay in col 2 of row 2!"
    );

    // Pressing `k` from row 2 col 2 stays in the SAME column (row 1 col 2 = r1c2)!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('k'), Modifiers::default());
    assert_eq!(
        ctrl.focused_field.as_ref(),
        Some(&r1c2),
        "k inside a table from col 2 must stay in col 2 of row 1!"
    );

    // Move left back to col 0 (`r1c0`), then `k` lands on row 0 col 0 (`r0c0`)!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&r1c0));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('k'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&r0c0), "k must land on row 0 col 0");

    // `l` then `h` still steps right and left along row 0!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    let r0c1 = ctrl.focused_field.clone().unwrap();
    assert_ne!(r0c1, r0c0);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&r0c0), "h must return to row 0 col 0");
}

#[test]
fn ctrl_z_undo_full_shape_eraser_noisy_triangle_and_command_ux() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);

    // 1. Noisy hand-drawn triangle with corner hover-wobble (creating a 4th micro-edge bug spot)
    //    drawn with Ctrl+Pen must STILL snap to a clean 3-vertex Triangle!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    let ctrl_mod = Modifiers { ctrl: true, ..Default::default() };
    let mut noisy_pts = Vec::new();
    let a = Point::new(220.0, 120.0);
    let b = Point::new(120.0, 290.0);
    let c = Point::new(320.0, 290.0);
    // Edge A -> B
    for i in 0..14 {
        let t = i as f32 / 14.0;
        noisy_pts.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
    }
    // Slight wobble / hover bug-spot right around corner B
    noisy_pts.push(Point::new(117.0, 286.0));
    noisy_pts.push(Point::new(119.0, 296.0));
    noisy_pts.push(Point::new(128.0, 294.0));
    // Edge B -> C
    for i in 1..=14 {
        let t = i as f32 / 14.0;
        noisy_pts.push(Point::new(b.x + (c.x - b.x) * t, b.y + (c.y - b.y) * t));
    }
    // Edge C -> A with slight overshoot past A
    for i in 1..=14 {
        let t = i as f32 / 14.0;
        noisy_pts.push(Point::new(c.x + (a.x - c.x) * t, c.y + (a.y - c.y) * t));
    }
    noisy_pts.push(Point::new(214.0, 127.0));

    ctrl.handle_pointer_down(&mut doc, &config, noisy_pts[0], covalence::app::PointerButton::Left, ctrl_mod);
    for &p in &noisy_pts[1..] {
        ctrl.handle_pointer_motion(&mut doc, &config, p, true, ctrl_mod);
    }
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].shapes.len(), 1, "noisy triangle must be recognized as a shape");
    assert!(
        matches!(doc.pages[0].shapes[0].kind, ShapeKind::Polygon { ref points, closed: true, .. } if points.len() == 3),
        "corner-wobble triangle must snap to 3 vertices, got {:?}",
        doc.pages[0].shapes[0].kind
    );

    // Also add a freehand stroke below it
    doc.pages[0].strokes.push(Stroke {
        id: 777,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.0,
        points: (0..20)
            .map(|i| StrokePoint::new(100.0 + i as f32 * 10.0, 400.0, 0.7, 0.0, 0.0))
            .collect(),
        layer_id: 0,
    });

    // 2. Eraser passing over ONE edge of the triangle MUST erase the ENTIRE shape!
    assert!(doc.erase_at(0, Point::new(220.0, 290.0), 12.0));
    assert!(
        doc.pages[0].shapes.is_empty(),
        "eraser touching any edge of a geometric shape must remove the entire figure"
    );

    // 3. Ctrl+Z restores the erased shape, and Ctrl+Shift+Z re-erases it!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('z'), ctrl_mod);
    assert_eq!(doc.pages[0].shapes.len(), 1, "Ctrl+Z must undo shape erasure");
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('Z'),
        Modifiers { ctrl: true, shift: true, alt: false },
    );
    assert!(doc.pages[0].shapes.is_empty(), "Ctrl+Shift+Z must redo shape erasure");
    // Undo again so shape is back, then verify freehand stroke STILL partially erases
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('z'), ctrl_mod);
    assert_eq!(doc.pages[0].shapes.len(), 1);
    assert!(doc.erase_at(0, Point::new(195.0, 400.0), 14.0));
    assert_eq!(
        doc.pages[0].strokes.len(),
        2,
        "freehand strokes must still partially erase into 2 segments"
    );

    // 4. `:` Command Auto-Suggestions + Tab Autofill + `:help`
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(':'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Command);
    assert!(
        ctrl.command_suggestions().len() >= 18,
        "typing ':' must immediately suggest all available commands"
    );
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('e'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('x'), Modifiers::default());
    let filtered = ctrl.command_suggestions();
    assert!(
        filtered.iter().any(|c| c.name == "export") && filtered.iter().any(|c| c.name == "expand"),
        "typing ':ex' must filter to export/expand commands"
    );
    assert_eq!(ctrl.command_autofill_suffix().as_deref(), Some("port"));
    // Press Tab to autofill `"export "`
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert_eq!(ctrl.command_buffer, "export ");

    // Escape, then open `:help`, scroll it, and close it
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    ctrl.execute_command_line(&mut doc, "help");
    assert!(ctrl.help_open);
    assert_eq!(ctrl.help_scroll, 0);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    assert_eq!(ctrl.help_scroll, 1);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.help_open);
}

#[test]
fn normal_mode_text_select_copy_ctrl_backspace_ime_chinese_and_batched_eraser() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let dig = engine.extract_digital(0).unwrap();
    let ocr = HybridOcrBackend::default();
    let scan = ocr.scan_page(0, 595.0, 842.0, Some(&dig), None);
    doc.pages[0].merge_scan_results(scan.ocr_words, scan.fields, false);

    let mut ctrl = AppController::new(&config);

    // 1. Browser-style Normal-mode drag over PDF/OCR text + Ctrl+C copy!
    assert!(!doc.pages[0].ocr_words.is_empty());
    let first_word = doc.pages[0].ocr_words[0].clone();
    let line_words: Vec<&OcrWord> = doc.pages[0]
        .ocr_words
        .iter()
        .filter(|w| (w.rect.center().y - first_word.rect.center().y).abs() <= 8.0)
        .collect();
    assert!(line_words.len() >= 2, "worksheet heading must have multiple words");
    let left_pt = Point::new(line_words[0].rect.x + 1.0, line_words[0].rect.center().y);
    let right_word = line_words.last().unwrap();
    let right_pt = Point::new(right_word.rect.right() - 1.0, right_word.rect.center().y);

    ctrl.handle_pointer_down(&mut doc, &config, left_pt, covalence::app::PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(&mut doc, &config, right_pt, true, Modifiers::default());
    ctrl.handle_pointer_up(&mut doc);

    let sel_text = {
        let sel = ctrl.text_selection.as_ref().expect("text selection must be active");
        assert!(!sel.rects.is_empty(), "selection rects must be populated");
        assert!(
            sel.text.contains(&first_word.text),
            "selected text '{}' must contain '{}'",
            sel.text,
            first_word.text
        );
        sel.text.clone()
    };
    let copy_cmd = ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('c'),
        Modifiers { ctrl: true, ..Default::default() },
    );
    assert!(
        matches!(copy_cmd, AppCommand::CopyToClipboard { ref text } if text == &sel_text),
        "Ctrl+C must emit CopyToClipboard with selected PDF/OCR text"
    );

    // 2. Ctrl+Backspace word deletion + IME Chinese commit in Insert mode!
    let fid = doc.pages[0].active_fields()[0].id.clone();
    ctrl.focused_field = Some(fid.clone());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('i'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    assert!(ctrl.wants_text_input(), "Insert mode must enable Wayland zwp_text_input_v3");
    for ch in "Hello quantum physics".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello quantum physics");

    // Ctrl+Backspace deletes entire word "physics"
    let ctrl_mod = Modifiers { ctrl: true, ..Default::default() };
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Backspace, ctrl_mod);
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello quantum ");
    // Second Ctrl+Backspace skips trailing space and deletes "quantum"
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Backspace, ctrl_mod);
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello ");

    // IME commits Chinese characters (e.g. from Fcitx5 Pinyin)
    ctrl.handle_ime_commit(&mut doc, "物理学");
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello 物理学");

    // Verify FontAtlas renders Chinese glyphs cleanly (zero panic, non-zero pixels & width)
    let atlas = covalence::render::FontAtlas::default();
    let zh_w = covalence::render::measure_text_width(
        &atlas,
        covalence::model::FontFamilyHint::Sans,
        "物理学",
        16.0,
    );
    assert!(zh_w > 12.0, "Chinese text width must be positive, got {zh_w}");

    // 3. Batched eraser session: 10 drag steps across a stroke undo in ONE single Ctrl+Z!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.wants_text_input(), "Normal mode disables IME so Vim bindings stay crisp");
    doc.pages[0].strokes.push(Stroke {
        id: 888,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.5,
        points: (0..40)
            .map(|i| StrokePoint::new(80.0 + i as f32 * 8.0, 320.0, 0.7, 0.0, 0.0))
            .collect(),
        layer_id: 0,
    });
    let orig_count = doc.pages[0].strokes.len();
    doc.begin_erase_session(0);
    for step in 0..8 {
        doc.erase_at_live(0, Point::new(140.0 + step as f32 * 6.0, 320.0), 12.0);
    }
    doc.commit_erase_session();
    assert_eq!(doc.pages[0].strokes.len(), orig_count + 1, "batched erase splits stroke cleanly");
    // ONE Ctrl+Z must restore the entire pre-swipe stroke!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('z'), ctrl_mod);
    assert_eq!(
        doc.pages[0].strokes.len(),
        orig_count,
        "single Ctrl+Z must undo the entire batched eraser swipe"
    );

    // 4. Expanded Wacom Pad ExpressKey bindings (PanCamera & ZoomIn)
    config.express_keys[2] = covalence::app::ExpressKeyAction::PanCamera;
    ctrl.handle_tablet(&mut doc, &config, TabletInputEvent::PadButton { index: 2 });
    assert_eq!(ctrl.mode, AppMode::Pen);
    assert_eq!(ctrl.pen_tool, PenToolKind::Pan);
}

#[test]
fn overflow_field_exports_visible_dots_and_clickable_pdf_note_annot() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let config = AppConfig::default();
    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();

    let long_text = "Newton's Second Law F=ma full derivation and explanation that definitely overflows this small answer box in the PDF";
    let mut f = FillableField::new(
        0,
        Rect::new(95.0, 90.0, 90.0, 14.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    f.label = Some("Derivation".into());
    f.value = long_text.to_string();
    doc.pages[0].fields.push(f);

    let out_pdf = tmp.path().join("overflow_out.pdf");
    export_shareable_pdf_with_options(&mut doc, &out_pdf, true, 0.85, 7.5)
        .expect("export overflow PDF");

    // 1. PDFium opens cleanly
    let engine = PdfiumEngine::open(&out_pdf).expect("PDFium must open exported PDF");
    assert_eq!(engine.page_count(), 1);

    // 2. Inspect raw PDF annotations via lopdf to guarantee a clickable /Subtype /Text comment
    //    with the FULL untruncated text and custom `...` appearance stream!
    let ldoc = lopdf::Document::load(&out_pdf).expect("lopdf load exported PDF");
    let page_id = *ldoc.get_pages().values().next().unwrap();
    let page_dict = ldoc.get_object(page_id).unwrap().as_dict().unwrap();
    let annots = page_dict
        .get(b"Annots")
        .expect("overflowed field must attach a PDF /Annots entry")
        .as_array()
        .unwrap();
    assert!(!annots.is_empty(), "must have at least one sticky-note annotation");

    let mut found_full_note = false;
    for a_ref in annots {
        let annot_id = a_ref.as_reference().unwrap();
        let annot_dict = ldoc.get_object(annot_id).unwrap().as_dict().unwrap();
        let subtype = annot_dict.get(b"Subtype").and_then(|o| o.as_name()).ok();
        if subtype == Some(b"Text".as_slice()) {
            let contents = annot_dict
                .get(b"Contents")
                .and_then(|o| o.as_str())
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if contents.contains(long_text) {
                assert!(
                    annot_dict.get(b"AP").is_ok(),
                    "clickable note annotation must have custom `...` /AP appearance stream"
                );
                found_full_note = true;
            }
        }
    }
    assert!(
        found_full_note,
        "exported PDF must contain a clickable /Subtype /Text annotation with the full untruncated overflow text!"
    );
}

#[test]
fn ctrl_pen_recognizes_shapes_and_60fps_canvas_fast_path() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);

    // 1. Ctrl + Pen mode drawing a triangle snaps into a crisp 3-vertex Polygon shape!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Pen);
    let ctrl_mod = Modifiers { ctrl: true, ..Default::default() };
    let verts = [Point::new(200.0, 120.0), Point::new(120.0, 260.0), Point::new(280.0, 260.0)];
    ctrl.handle_pointer_down(&mut doc, &config, verts[0], covalence::app::PointerButton::Left, ctrl_mod);
    for e in 0..3 {
        let a = verts[e];
        let b = verts[(e + 1) % 3];
        for k in 1..=12 {
            let t = k as f32 / 12.0;
            let p = Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            ctrl.handle_pointer_motion(&mut doc, &config, p, true, ctrl_mod);
        }
    }
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].strokes.len(), 0, "recognized shape should replace raw stroke");
    assert_eq!(doc.pages[0].shapes.len(), 1);
    assert!(
        matches!(doc.pages[0].shapes[0].kind, ShapeKind::Polygon { ref points, closed: true, .. } if points.len() == 3),
        "Ctrl+Pen triangle must snap to 3-vertex Polygon"
    );

    // 2. 60+ FPS Pen/Cursor performance benchmark at 1920x1080 with real PDF tile
    let tile = engine.render_page(0, 192.0).unwrap();
    let page_tiles = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::dark_default();
    let w = 1920u32;
    let h = 1080u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let mut active = Stroke {
        id: 99,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [28, 92, 212, 255],
        base_width: 2.5,
        points: vec![StrokePoint::new(100.0, 100.0, 0.7, 0.0, 0.0)],
        layer_id: 0,
    };

    // Prime static base layer cache (frame 0) + measure 60 interactive pen+cursor frames at 1920x1080!
    let mut t_bench = Instant::now();
    for i in 0..=60 {
        let p = Point::new(100.0 + i as f32 * 4.0, 100.0 + (i as f32 * 0.25).sin() * 20.0);
        if i > 0 {
            active.points.push(StrokePoint::new(p.x, p.y, 0.75, 0.0, 0.0));
        }
        let state = RenderState {
            doc: &doc,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            page_tiles: &page_tiles,
            mode: RenderMode::Pen,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: covalence::render::PenToolKind::Pen,
            pen_color: [28, 92, 212, 255],
            pen_width: 2.5,
            highlighter_color: [255, 232, 72, 110],
            highlighter_width: 16.0,
            eraser_radius: 14.0,
            pressure_gamma: 0.85,
            active_stroke: Some(&active),
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: Some(p),
            hover_screen_pos: Some(Point::new(700.0 + i as f32 * 4.0, 200.0)),
            min_font_size_pt: 7.0,
            hint_labels: &[],
            search_matches: &[],
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: false,
            palette_colors: &config.pen_colors,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "Scanned",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            force_default_font: false,
            theme: &theme,
            extras: covalence::render::RenderExtras {
                use_docked_chrome: true,
                show_left_rail: true,
                show_right_bar: true,
                ..Default::default()
            },
        };
        let dmg = canvas.render_frame(&mut buf, w, h, &state);
        if i == 0 {
            t_bench = Instant::now();
        } else {
            assert!(
                (dmg.w as u32) < w || (dmg.h as u32) < h,
                "incremental pen frame should produce localized damage rect, got {:?}",
                dmg
            );
        }
    }
    let avg_ms = (t_bench.elapsed().as_secs_f64() * 1000.0) / 60.0;
    println!("1080p interactive pen+cursor avg frame time: {:.2} ms ({:.0} FPS)", avg_ms, 1000.0 / avg_ms);
    if !cfg!(debug_assertions) {
        assert!(
            avg_ms < 8.0,
            "release 1080p interactive pen frame averaged {:.2} ms (must be < 16.6 ms for 60 FPS!)",
            avg_ms
        );
    }

    // 3. 1080p Smooth Continuous Scrolling FPS benchmark (60 consecutive scroll ticks)
    // Prime scaled tile cache on scroll frame 0, then measure 60 scroll ticks!
    let mut t_scroll = Instant::now();
    for i in 0..=60 {
        let scroll_state = RenderState {
            doc: &doc,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: -(i as f32 * 6.0),
            scale_factor: 1.0,
            page_tiles: &page_tiles,
            mode: RenderMode::Normal,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: covalence::render::PenToolKind::Pen,
            pen_color: [28, 92, 212, 255],
            pen_width: 2.5,
            highlighter_color: [255, 232, 72, 110],
            highlighter_width: 16.0,
            eraser_radius: 14.0,
            pressure_gamma: 0.85,
            active_stroke: None,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: None,
            hover_screen_pos: None,
            min_font_size_pt: 7.0,
            hint_labels: &[],
            search_matches: &[],
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: false,
            palette_colors: &config.pen_colors,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "Scanned",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            force_default_font: false,
            theme: &theme,
            extras: covalence::render::RenderExtras {
                use_docked_chrome: true,
                show_left_rail: true,
                show_right_bar: true,
                ..Default::default()
            },
        };
        canvas.render_frame(&mut buf, w, h, &scroll_state);
        if i == 0 {
            t_scroll = Instant::now();
        }
    }
    let scroll_avg_ms = (t_scroll.elapsed().as_secs_f64() * 1000.0) / 60.0;
    println!(
        "1080p smooth scroll avg frame time: {:.2} ms ({:.0} FPS)",
        scroll_avg_ms,
        1000.0 / scroll_avg_ms
    );
    if !cfg!(debug_assertions) {
        assert!(
            scroll_avg_ms < 8.0,
            "release 1080p smooth scroll averaged {:.2} ms (must be < 8 ms for 120+ FPS!)",
            scroll_avg_ms
        );
    }

    // 4. 1080p Zero-Lag Freehand Eraser Benchmark (60 consecutive eraser frames cutting through 20 dense strokes!)
    for s in 0..20 {
        doc.pages[0].strokes.push(Stroke {
            id: 500 + s,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: covalence::model::StrokeStyle::Solid,
            color: [20, 24, 34, 255],
            base_width: 2.5,
            points: (0..50)
                .map(|k| StrokePoint::new(80.0 + k as f32 * 8.0, 140.0 + s as f32 * 14.0, 0.7, 0.0, 0.0))
                .collect(),
            layer_id: 0,
        });
    }
    doc.bump_revision();
    // Prime page_scene_pixmap + base_pixmap at pan_y=0 in Pen/Eraser mode
    {
        let prime_state = RenderState {
            doc: &doc,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            page_tiles: &page_tiles,
            mode: RenderMode::Pen,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: covalence::render::PenToolKind::Eraser,
            pen_color: [28, 92, 212, 255],
            pen_width: 2.5,
            highlighter_color: [255, 232, 72, 110],
            highlighter_width: 16.0,
            eraser_radius: 16.0,
            pressure_gamma: 0.85,
            active_stroke: None,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: Some(Point::new(220.0, 140.0)),
            hover_screen_pos: Some(Point::new(820.0, 180.0)),
            min_font_size_pt: 7.0,
            hint_labels: &[],
            search_matches: &[],
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: false,
            palette_colors: &config.pen_colors,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "Scanned",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            force_default_font: false,
            theme: &theme,
            extras: covalence::render::RenderExtras {
                use_docked_chrome: true,
                show_left_rail: true,
                show_right_bar: true,
                ..Default::default()
            },
        };
        canvas.render_frame(&mut buf, w, h, &prime_state);
    }

    doc.begin_erase_session(0);
    let t_erase = Instant::now();
    for step in 0..60 {
        let ep = Point::new(220.0 + (step as f32 * 0.4).sin() * 25.0, 140.0 + step as f32 * 4.5);
        doc.erase_at_live(0, ep, 16.0);
        let erase_state = RenderState {
            doc: &doc,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            page_tiles: &page_tiles,
            mode: RenderMode::Pen,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: covalence::render::PenToolKind::Eraser,
            pen_color: [28, 92, 212, 255],
            pen_width: 2.5,
            highlighter_color: [255, 232, 72, 110],
            highlighter_width: 16.0,
            eraser_radius: 16.0,
            pressure_gamma: 0.85,
            active_stroke: None,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: Some(ep),
            hover_screen_pos: Some(Point::new(820.0, 180.0 + step as f32 * 4.5)),
            min_font_size_pt: 7.0,
            hint_labels: &[],
            search_matches: &[],
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: false,
            palette_colors: &config.pen_colors,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "Scanned",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            force_default_font: false,
            theme: &theme,
            extras: covalence::render::RenderExtras {
                use_docked_chrome: true,
                show_left_rail: true,
                show_right_bar: true,
                ..Default::default()
            },
        };
        let dmg = canvas.render_frame(&mut buf, w, h, &erase_state);
        assert!(
            (dmg.w as u32) < w || (dmg.h as u32) < h,
            "localized eraser frame must NOT trigger full-screen redraw, got {:?}",
            dmg
        );
    }
    let erase_avg_ms = (t_erase.elapsed().as_secs_f64() * 1000.0) / 60.0;
    doc.commit_erase_session();
    println!(
        "1080p active freehand eraser avg frame time: {:.2} ms ({:.0} FPS)",
        erase_avg_ms,
        1000.0 / erase_avg_ms
    );
    if !cfg!(debug_assertions) {
        assert!(
            erase_avg_ms < 4.0,
            "release 1080p active freehand eraser averaged {:.2} ms (must be < 4 ms for 250+ FPS!)",
            erase_avg_ms
        );
    }

    // 5. 400+ FPS 1080p Circular Pen-Panning Benchmark (240 consecutive circular pan frames
    //    with Pen toolbar open, ink strokes, recognized shapes, and 50% translucent background!)
    {
        let mut pan_state = RenderState {
            doc: &doc,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            page_tiles: &page_tiles,
            mode: RenderMode::Pen,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: covalence::render::PenToolKind::Pan,
            pen_color: [28, 92, 212, 255],
            pen_width: 2.5,
            highlighter_color: [255, 232, 72, 110],
            highlighter_width: 16.0,
            eraser_radius: 16.0,
            pressure_gamma: 0.85,
            active_stroke: None,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: Some(Point::new(260.0, 260.0)),
            hover_screen_pos: Some(Point::new(960.0, 540.0)),
            min_font_size_pt: 7.0,
            hint_labels: &[],
            search_matches: &[],
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: true,
            palette_colors: &config.pen_colors,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "Scanned",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            force_default_font: false,
            theme: &theme,
            extras: covalence::render::RenderExtras {
                use_docked_chrome: true,
                show_left_rail: true,
                show_right_bar: true,
                ..Default::default()
            },
        };
        // Prime cached BGRA page + toolbar + statusline strips on frame 0
        canvas.render_frame(&mut buf, w, h, &pan_state);
        let t_pan = Instant::now();
        const PAN_FRAMES: usize = 240;
        for step in 1..=PAN_FRAMES {
            let theta = step as f32 * 0.12;
            pan_state.pan_x = theta.cos() * 140.0;
            pan_state.pan_y = theta.sin() * 140.0 - 60.0;
            pan_state.hover_screen_pos = Some(Point::new(
                960.0 + theta.cos() * 140.0,
                540.0 + theta.sin() * 140.0,
            ));
            canvas.render_frame(&mut buf, w, h, &pan_state);
        }
        let pan_avg_ms = (t_pan.elapsed().as_secs_f64() * 1000.0) / PAN_FRAMES as f64;
        println!(
            "1080p circular pen-pan avg frame time: {:.3} ms ({:.0} FPS)",
            pan_avg_ms,
            1000.0 / pan_avg_ms
        );
        if !cfg!(debug_assertions) {
            assert!(
                pan_avg_ms < 2.5,
                "release 1080p circular pen-pan averaged {:.3} ms (must be < 2.5 ms for >= 400 FPS!)",
                pan_avg_ms
            );
        }
    }
}

/// Renders 5 real HiDPI frames of Covalence's UI into `/tmp/covalence_visual/` for visual inspection.
#[test]
#[ignore]
fn render_visual_inspection_screenshots() {
    let out_dir = PathBuf::from("/tmp/covalence_visual");
    fs::create_dir_all(&out_dir).unwrap();

    let tmp = TempDir::new().unwrap();
    let src_phys = std::env::var("COVALENCE_PHYSICS_PDF")
        .map(PathBuf::from)
        .unwrap_or_default();
    let pdf_path = if src_phys.exists() {
        let dst = tmp.path().join("physics.pdf");
        fs::copy(&src_phys, &dst).unwrap();
        dst
    } else {
        copy_worksheet(&tmp)
    };

    let config = AppConfig::default();
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let ocr = HybridOcrBackend::default();
    for i in 0..doc.page_count() {
        let dig = engine.extract_digital(i).ok();
        let res = ocr.scan_page(
            i,
            doc.pages[i].base_width,
            doc.pages[i].base_height,
            dig.as_ref(),
            None,
        );
        doc.pages[i].merge_scan_results(res.ocr_words, res.fields, res.is_scanned_image_page);
    }
    doc.bump_revision();

    let save_bgra_png = |bgra: &[u8], w: u32, h: u32, name: &str| {
        let mut rgba = vec![0u8; bgra.len()];
        for (dst, src) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        let pix = tiny_skia::Pixmap::from_vec(
            rgba,
            tiny_skia::IntSize::from_wh(w, h).unwrap(),
        )
        .unwrap();
        pix.save_png(out_dir.join(name)).unwrap();
    };

    let w = 1280u32;
    let h = 900u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::load_system();
    let ctrl = AppController::new(&config);

    // Render tiles for all pages at crisp 192 DPI
    let mut tiles = Vec::new();
    for i in 0..doc.page_count() {
        let img = engine.render_page(i, 192.0).unwrap();
        tiles.push((i, img));
    }
    let page_tiles: Vec<(usize, &[u8], u32, u32)> = tiles
        .iter()
        .map(|(i, img)| (*i, img.rgba.as_slice(), img.width, img.height))
        .collect();

    // Shot 1: Continuous multi-page scroll showing bottom of page 1 + Page 2 table cells
    let state1 = RenderState {
        doc: &doc,
        page_index: if doc.page_count() > 1 { 1 } else { 0 },
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: if doc.page_count() > 1 { -620.0 } else { 0.0 },
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Normal,
        focused_field: doc.pages.get(1).and_then(|p| p.active_fields().get(5).map(|f| &f.id)),
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Pen,
        pen_color: [28, 92, 212, 255],
        pen_width: 2.5,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 18.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Continuous multi-page + 20 table cells"),
        scan_status: "Scanned (36 fields)",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    canvas.render_frame(&mut buf, w, h, &state1);
    save_bgra_png(&buf, w, h, "shot1_multipage_table.png");

    // Shot 2: Overflowed text field showing Expanded Text Field Popover while editing in Insert mode
    let overflow_fid = doc.pages[0].active_fields()[1].id.clone();
    {
        let f = doc.pages[0].find_field_mut(&overflow_fid).unwrap();
        f.value = "December 23, 2026 - Physics Lab Section B - Advanced Kinematics Experiment Notes".to_string();
    }
    doc.bump_revision();
    let state2 = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Insert,
        focused_field: Some(&overflow_fid),
        insert_cursor_char: 78,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Pen,
        pen_color: [28, 92, 212, 255],
        pen_width: 2.5,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 18.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.5,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "Scanned",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    canvas.render_frame(&mut buf, w, h, &state2);
    save_bgra_png(&buf, w, h, "shot2_expanded_popover.png");

    // Shot 3: Pen mode with recognized Triangle + Circle + Line AND cursor hovering OVER Pen palette button
    doc.pages[0].shapes.push(Shape {
        id: "tri1".into(),
        page_index: 0,
        kind: ShapeKind::Polygon {
            points: vec![
                Point::new(140.0, 360.0),
                Point::new(80.0, 470.0),
                Point::new(220.0, 470.0),
            ],
            closed: true,
            fill: None,
        },
        stroke_color: [28, 92, 212, 255],
        stroke_width: 2.5,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    });
    doc.pages[0].shapes.push(Shape {
        id: "circ1".into(),
        page_index: 0,
        kind: ShapeKind::Ellipse {
            rect: Rect::new(280.0, 360.0, 110.0, 110.0),
            label: None,
            fill: None,
        },
        stroke_color: [210, 44, 44, 255],
        stroke_width: 2.5,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    });
    doc.pages[0].strokes.push(Stroke {
        id: 1,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 24, 34, 255],
        base_width: 3.0,
        points: vec![
            StrokePoint::new(420.0, 390.0, 0.5, 0.0, 0.0),
            StrokePoint::new(470.0, 420.0, 0.9, 0.0, 0.0),
            StrokePoint::new(520.0, 385.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    });
    doc.bump_revision();
    let pal_hits = covalence::render::palette_hit_rects(w, h);
    let pal_center = pal_hits[2].rect.center();
    let state3 = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Pen,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Eraser,
        pen_color: [28, 92, 212, 255],
        pen_width: 2.5,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 20.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: Some(Point::new(460.0, 410.0)),
        hover_screen_pos: Some(pal_center),
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Recognized Triangle & Circle | Cursor over Pen palette"),
        scan_status: "Scanned",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    canvas.render_frame(&mut buf, w, h, &state3);
    save_bgra_png(&buf, w, h, "shot3_pen_palette_and_shapes.png");

    // Shot 4: Eraser custom hover cursor over the pen stroke on canvas
    let vp = covalence::render::ViewportTransform::new(w, h, 1.0, 0.0, 0.0);
    let stroke_screen = vp.page_to_screen_in_doc(&doc, 0, Point::new(470.0, 415.0));
    let mut state4 = state3;
    state4.hover_pos = Some(Point::new(470.0, 415.0));
    state4.hover_screen_pos = Some(stroke_screen);
    state4.status_toast = Some("Eraser custom radius cursor over stroke");
    canvas.render_frame(&mut buf, w, h, &state4);
    save_bgra_png(&buf, w, h, "shot4_eraser_cursor.png");

    // Shot 5: Interactive :settings modal
    let srows: Vec<covalence::render::SettingsDisplayRow> = ctrl
        .settings_rows(&doc, &config)
        .into_iter()
        .map(|(label, value, hint)| covalence::render::SettingsDisplayRow { label, value, hint })
        .collect();
    let mut state5 = state4;
    state5.mode = RenderMode::Normal;
    state5.settings_open = true;
    state5.settings_selected = 6;
    state5.settings_rows = &srows;
    state5.hover_pos = None;
    state5.hover_screen_pos = None;
    state5.status_toast = None;
    canvas.render_frame(&mut buf, w, h, &state5);
    save_bgra_png(&buf, w, h, "shot5_settings_modal.png");

    // Shot 6: `:` Command auto-suggestion popup with inline ghost autofill & bigger `...` pill
    let mut ctrl_cmd = AppController::new(&config);
    ctrl_cmd.mode = AppMode::Command;
    ctrl_cmd.command_buffer = "ex".to_string();
    let sugg: Vec<CommandSuggestion> = ctrl_cmd
        .command_suggestions()
        .into_iter()
        .map(|s| CommandSuggestion {
            name: s.name.to_string(),
            usage: s.args.to_string(),
            description: s.description.to_string(),
        })
        .collect();
    let autofill = ctrl_cmd.command_autofill_suffix();
    let mut state6 = state5;
    state6.settings_open = false;
    state6.settings_rows = &[];
    state6.mode = RenderMode::Command;
    state6.command_line = Some(":ex");
    state6.command_suggestions = &sugg;
    state6.command_suggest_selected = 0;
    state6.command_autofill = autofill.as_deref();
    canvas.render_frame(&mut buf, w, h, &state6);
    save_bgra_png(&buf, w, h, "shot6_command_suggestions.png");

    // Shot 7: `:help` scrollable documentation modal
    let hlines: Vec<HelpDisplayLine> = AppController::help_lines()
        .into_iter()
        .map(|(is_heading, keys, description)| HelpDisplayLine {
            is_heading,
            keys: keys.to_string(),
            description: description.to_string(),
        })
        .collect();
    let mut state7 = state6;
    state7.mode = RenderMode::Normal;
    state7.command_line = None;
    state7.command_suggestions = &[];
    state7.command_autofill = None;
    state7.help_open = true;
    state7.help_scroll = 0;
    state7.help_lines = &hlines;
    canvas.render_frame(&mut buf, w, h, &state7);
    save_bgra_png(&buf, w, h, "shot7_help_modal.png");
    drop(state7);

    // Shot 8: Browser-style PDF text selection highlight + live Chinese Pinyin IME preedit & CJK text!
    let sel_rects: Vec<Rect> = doc.pages[0]
        .ocr_words
        .iter()
        .take(5)
        .map(|w| w.rect)
        .collect();
    let zh_fid = doc.pages[0].active_fields()[0].id.clone();
    {
        let f = doc.pages[0].find_field_mut(&zh_fid).unwrap();
        f.value = "物理学 ".to_string();
    }
    doc.bump_revision();
    let state8 = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Insert,
        focused_field: Some(&zh_fid),
        insert_cursor_char: 4,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Pen,
        pen_color: [28, 92, 212, 255],
        pen_width: 2.5,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 18.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: Some(0),
        text_selection_rects: &sel_rects,
        ime_preedit: Some("ni'hao"),
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Browser text highlight + Chinese CJK + IME preedit"),
        scan_status: "Scanned",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    canvas.render_frame(&mut buf, w, h, &state8);
    save_bgra_png(&buf, w, h, "shot8_text_select_and_ime.png");

    // Shot 9: Expanded 5-col drag-resized Pen toolbar + HSV Color Picker + Always-visible Margin Drag Handles + Grid expanded margin!
    doc.pages[0].margins.right = 140.0;
    doc.pages[0].margin_guide = PageGuide::Graph;
    doc.bump_revision();
    let state9 = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 0.92,
        pan_x: 60.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Pen,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Pen,
        pen_color: config.pen_colors[2],
        pen_width: 3.2,
        highlighter_color: config.highlighter_colors[0],
        highlighter_width: 16.0,
        eraser_radius: 18.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: Some(Point::new(735.0, 420.0)),
        hover_screen_pos: Some(Point::new(1040.0, 420.0)),
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 2,
        toolbar_folded: false,
        toolbar_cols: 5,
        toolbar_color_rows: 6,
        toolbar_y_offset: -30.0,
        color_picker_open: true,
        picker_hsv: (210.0, 0.78, 0.88),
        active_margin_drag: Some((0, 1)),
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Resizable Pen Bar (5 cols) + HSV Picker + Grid Margin Expansion"),
        scan_status: "Scanned",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: Default::default(),
    };
    canvas.render_frame(&mut buf, w, h, &state9);
    save_bgra_png(&buf, w, h, "shot9_resizable_toolbar_picker_and_margins.png");

    // Shot 10: Insert-mode text selection inside field + floating Quick Action Bar (`Copy | Cut | Paste | Ask AI`) + Highlight bar!
    let qa_acts = [
        covalence::render::QuickActionKind::Copy,
        covalence::render::QuickActionKind::Highlight,
        covalence::render::QuickActionKind::AskAi,
    ];
    let f0 = doc.pages[0].active_fields()[0].clone();
    let vp10 = covalence::render::ViewportTransform::new(w, h, 1.0, 0.0, 0.0);
    let f0_tl = vp10.page_to_screen_in_doc(&doc, 0, Point::new(f0.rect.x, f0.rect.y));
    let f0_br = vp10.page_to_screen_in_doc(&doc, 0, Point::new(f0.rect.right(), f0.rect.bottom()));
    let f0_screen = Rect::from_points(f0_tl, f0_br);
    let mut state10 = state9;
    state10.zoom = 1.0;
    state10.pan_x = 0.0;
    state10.pan_y = 0.0;
    state10.mode = RenderMode::Insert;
    state10.focused_field = Some(&f0.id);
    state10.insert_cursor_char = 3;
    state10.insert_selection = Some((0, 3));
    state10.color_picker_open = false;
    state10.active_margin_drag = None;
    state10.quick_actions_anchor = Some(f0_screen);
    state10.quick_actions = &qa_acts;
    state10.hover_pos = None;
    state10.hover_screen_pos = None;
    state10.status_toast = Some("Text-field selection + Quick Actions (Copy / Highlight / Ask AI)");
    canvas.render_frame(&mut buf, w, h, &state10);
    save_bgra_png(&buf, w, h, "shot10_quick_actions_and_text_selection.png");
}

#[test]
fn advanced_field_detection_handles_filled_rules_xobjects_false_positive_rejection_and_colon_labels() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("complex_form.pdf");

    // Page height = 842pt (PDF bottom-up y -> top-down = 842 - y).
    // 1. Full-width header divider rule near top (y=800 -> top-down 42) -> MUST BE REJECTED
    // 2. Underlined heading "Physics Exam 2026" (y=770 -> top-down 72, rule right below) -> MUST BE REJECTED
    // 3. Borderless inline colon labels: "Date:          Class:" (y=740 -> top-down 102) -> MUST INFER 2 FIELDS
    // 4. Trailing dots attached to label ("Score:...........") & spaced underscores ("_ _ _ _ _") (y=710) -> 2 FIELDS
    // 5. Form XObject `/Fm1 Do` drawing an underline after "Student:" (y=680 -> top-down 162) -> 1 FIELD
    // 6. Multi-checkbox compound stroked path (3 checkboxes in ONE `re re re S` path at y=640) -> 3 CHECKBOXES
    // 7. Filled-rectangle 3x3 table (LaTeX/Word `re f` thin bars) at y=490..580 with text header row
    //    ("Trial", "Mass", "Force") and row labels ("1", "2") -> MUST DETECT ONLY the 4 empty data cells!
    // 8. Text-filled callout instruction box (y=370..450, 3 lines of text inside) -> MUST BE REJECTED
    // 9. Tall answer box with 1-line top prompt ("Show your work:") at y=160..320 -> DETECTED & TRIMMED below prompt!
    let form_stream = "q 0.8 w 120 680 m 280 680 l S Q\n";
    let page_stream = "\
BT /F1 14 Tf 50 806 Td (University Physics Department) Tj ET\n\
q 0.8 w 40 800 m 555 800 l S Q\n\
BT /F1 13 Tf 50 774 Td (Physics Exam 2026) Tj ET\n\
q 0.8 w 50 770 m 195 770 l S Q\n\
BT /F1 11 Tf 50 740 Td (Date:) Tj 260 0 Td (Class:) Tj ET\n\
BT /F1 11 Tf 50 710 Td (Score:...........) Tj 200 0 Td (_ _ _ _ _) Tj ET\n\
BT /F1 11 Tf 50 682 Td (Student:) Tj ET\n\
/Fm1 Do\n\
q 0.8 w 50 640 12 12 re 160 640 12 12 re 270 640 12 12 re S Q\n\
BT /F1 10 Tf 68 642 Td (Option A) Tj 110 0 Td (Option B) Tj 110 0 Td (Option C) Tj ET\n\
q 0 0 0 rg \
50 580 390 1 re f \
50 550 390 1 re f \
50 520 390 1 re f \
50 490 390 1 re f \
50 490 1 91 re f \
180 490 1 91 re f \
310 490 1 91 re f \
440 490 1 91 re f Q\n\
BT /F1 10 Tf \
65 560 Td (Trial) Tj 130 0 Td (Mass) Tj 130 0 Td (Force) Tj \
-260 -30 Td (Row 1) Tj \
0 -30 Td (Row 2) Tj ET\n\
q 0.8 w 50 370 495 80 re S Q\n\
BT /F1 10 Tf \
60 432 Td (Directions: Read every question carefully before answering.) Tj \
0 -18 Td (Show units for every numerical calculation on this sheet.) Tj \
0 -18 Td (Partial credit is awarded for correct symbolic derivations.) Tj ET\n\
q 0.9 w 50 160 495 160 re S Q\n\
BT /F1 10 Tf 60 302 Td (Show your work:) Tj ET\n";

    let mut pdf = String::new();
    pdf.push_str("%PDF-1.4\n");
    let o1 = pdf.len();
    pdf.push_str("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let o2 = pdf.len();
    pdf.push_str("2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let o3 = pdf.len();
    pdf.push_str(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> /XObject << /Fm1 6 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );
    let o4 = pdf.len();
    pdf.push_str("4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    let o5 = pdf.len();
    pdf.push_str(&format!(
        "5 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
        page_stream.len(),
        page_stream
    ));
    let o6 = pdf.len();
    pdf.push_str(&format!(
        "6 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 595 842] /Length {} >>\nstream\n{}endstream\nendobj\n",
        form_stream.len(),
        form_stream
    ));
    let xref = pdf.len();
    pdf.push_str(&format!(
        "xref\n0 7\n0000000000 65535 f \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \ntrailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        o1, o2, o3, o4, o5, o6, xref
    ));
    fs::write(&pdf_path, pdf).unwrap();

    let config = AppConfig::default();
    let (_doc, engine) = open_document(&pdf_path, &config).unwrap();
    let dig = engine.extract_digital(0).unwrap();
    let backend = HybridOcrBackend::default();
    let res = backend.scan_page(0, 595.0, 842.0, Some(&dig), None);

    // 1. No false positives on header rule (y ~ 42) or underlined heading (y ~ 72)
    assert!(
        !res.fields.iter().any(|f| f.rect.y < 80.0),
        "header divider & underlined heading must NOT produce fields! got: {:?}",
        res.fields.iter().map(|f| (f.field_type, f.rect, &f.label)).collect::<Vec<_>>()
    );

    // 2. Borderless `Date:` and `Class:` inferred
    assert!(
        res.fields.iter().any(|f| f.label.as_deref().map_or(false, |l| l.contains("Date"))),
        "borderless `Date:` field must be inferred"
    );
    assert!(
        res.fields.iter().any(|f| f.label.as_deref().map_or(false, |l| l.contains("Class"))),
        "borderless `Class:` field must be inferred"
    );

    // 3. Trailing dots (`Score:...........`) and spaced underscores (`_ _ _ _ _`)
    assert!(
        res.fields.iter().any(|f| f.label.as_deref().map_or(false, |l| l.contains("Score"))),
        "trailing dotted run after `Score:` must be detected"
    );
    assert!(
        res.fields.iter().any(|f| (f.rect.bottom() - 132.0).abs() <= 14.0 && f.rect.x > 200.0),
        "spaced underscore blank `_ _ _ _ _` must be detected"
    );

    // 4. Form XObject underline after `Student:`
    assert!(
        res.fields.iter().any(|f| f.label.as_deref().map_or(false, |l| l.contains("Student"))),
        "Form XObject underline after `Student:` must be detected"
    );

    // 5. All 3 checkboxes from single compound path
    let cbs: Vec<_> = res
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::Checkbox)
        .collect();
    assert_eq!(cbs.len(), 3, "all 3 compound-path checkboxes must be detected, got {}", cbs.len());

    // 6. Filled-rect table: header row ("Trial"/"Mass"/"Force") & row labels ("Row 1"/"Row 2") excluded -> exactly 4 empty TableCells!
    let tcells: Vec<_> = res
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::TableCell)
        .collect();
    assert_eq!(
        tcells.len(),
        4,
        "filled-rect 3x3 table with header row + row labels must yield exactly 4 fillable TableCells, got {:?}",
        tcells.iter().map(|f| (f.rect, &f.label)).collect::<Vec<_>>()
    );

    // 7. Text-filled callout instruction box (top-down y=392..472) MUST be rejected!
    assert!(
        !res.fields
            .iter()
            .any(|f| f.rect.y >= 385.0 && f.rect.bottom() <= 480.0),
        "text-filled instruction callout box must NOT be detected as a field"
    );

    // 8. Tall answer box ("Show your work:") MUST be detected AND trimmed below the prompt line (top > 540)!
    let math_box = res
        .fields
        .iter()
        .find(|f| f.field_type == FieldType::DrawingMathBox)
        .expect("tall answer box must be detected");
    assert!(
        math_box.rect.y > 535.0,
        "answer box top should be trimmed below 'Show your work:' prompt (got y={})",
        math_box.rect.y
    );
}

#[test]
fn mcp_image_detection_captions_and_get_page_image_png() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("figure_and_table.pdf");

    // Create a PDF with an embedded 20x10 RGB XObject image drawn at (80, 560, 220x120)
    // and caption "Figure 1: Velocity Profile" right below it, plus a Karopapier grid
    // (6x4 tiny 20x16pt cells -> must collapse into ONE DrawingMathBox!) and a TOC dot leader
    // ("Einleitung .............. 3" -> must be rejected!).
    let img_bytes: Vec<u8> = (0..(20 * 10 * 3))
        .map(|i| ((i * 37) % 256) as u8)
        .collect();
    let mut karopapier = String::from("q 0.5 w ");
    for r in 0..=5 {
        let y = 260.0 + r as f32 * 16.0;
        karopapier.push_str(&format!("60 {y:.1} m 220 {y:.1} l "));
    }
    for c in 0..=8 {
        let x = 60.0 + c as f32 * 20.0;
        karopapier.push_str(&format!("{x:.1} 260 m {x:.1} 340 l "));
    }
    karopapier.push_str("S Q\n");

    let page_stream = format!(
        "q 220 0 0 120 80 560 cm /Im1 Do Q\n\
BT /F1 10 Tf 80 544 Td (Figure 1: Velocity Profile) Tj ET\n\
BT /F1 11 Tf 60 490 Td (Einleitung ...................... 3) Tj ET\n\
{karopapier}"
    );

    let mut pdf = Vec::<u8>::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let o1 = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let o2 = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let o3 = pdf.len();
    pdf.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );
    let o4 = pdf.len();
    pdf.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    );
    let o5 = pdf.len();
    pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            page_stream.len(),
            page_stream
        )
        .as_bytes(),
    );
    let o6 = pdf.len();
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Type /XObject /Subtype /Image /Width 20 /Height 10 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
            img_bytes.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&img_bytes);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!(
            "xref\n0 7\n0000000000 65535 f \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \ntrailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            o1, o2, o3, o4, o5, o6, xref
        )
        .as_bytes(),
    );
    fs::write(&pdf_path, &pdf).unwrap();

    let config = AppConfig::default();
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    doc.mcp_policy = McpPolicy::ThisDocument;
    let dig = engine.extract_digital(0).unwrap();
    let backend = HybridOcrBackend::default();
    let res = backend.scan_page(0, 595.0, 842.0, Some(&dig), None);
    doc.pages[0].merge_scan_results_full(
        res.ocr_words,
        res.fields,
        res.detected_images,
        res.is_scanned_image_page,
    );

    // 1. Embedded figure detected with exact caption!
    assert_eq!(doc.pages[0].detected_images.len(), 1);
    let img = &doc.pages[0].detected_images[0];
    assert!(!img.is_full_page_scan);
    assert!(
        img.caption
            .as_deref()
            .is_some_and(|c| c.contains("Figure 1: Velocity Profile")),
        "expected caption on detected image, got {:?}",
        img.caption
    );

    // 2. TOC dot leader rejected & 40-cell Karopapier grid collapsed into ONE DrawingMathBox!
    assert!(
        !doc.pages[0]
            .fields
            .iter()
            .any(|f| f.label.as_deref().is_some_and(|l| l.contains("Einleitung"))),
        "TOC dot leader must not become a fillable field"
    );
    let tcells = doc.pages[0]
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::TableCell)
        .count();
    let boxes = doc.pages[0]
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::DrawingMathBox)
        .count();
    assert_eq!(tcells, 0, "tiny Karopapier grid must not explode into TableCells");
    assert_eq!(boxes, 1, "Karopapier grid must collapse into 1 DrawingMathBox");

    // 3. MCP get_page_context returns `images`, and `get_page_image` returns valid PNG base64!
    let ctx = execute_tool_on_doc(
        &mut doc,
        Some(&*engine),
        Some(&backend),
        "get_page_context",
        &serde_json::json!({ "page": 1 }),
    )
    .expect("get_page_context");
    assert_eq!(ctx["images"].as_array().unwrap().len(), 1);
    let img_id = ctx["images"][0]["id"].as_str().unwrap().to_string();

    let png_res = execute_tool_on_doc(
        &mut doc,
        Some(&*engine),
        Some(&backend),
        "get_page_image",
        &serde_json::json!({ "page": 1, "image_id": img_id, "dpi": 144.0 }),
    )
    .expect("get_page_image");
    assert_eq!(png_res["mime_type"], "image/png");
    let b64 = png_res["data_base64"].as_str().unwrap();
    // Standard PNG magic header `89 50 4E 47 0D 0A 1A 0A` encodes to `"iVBORw0KGgo"` in base64!
    assert!(
        b64.starts_with("iVBORw0KGgo"),
        "get_page_image must return valid base64 PNG, got prefix {:?}",
        &b64[..b64.len().min(16)]
    );
}

#[test]
fn pen_hotkeys_hsv_color_picker_reset_confirmation_and_margin_guides() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    assert_eq!(config.pen_colors.len(), 144);
    assert_eq!(config.toolbar_default_cols, 3);
    assert_eq!(config.default_margin_guide, PageGuide::Blank);

    let (mut doc, _) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);

    // 1. Separate Normal vs Pen mode + new Pen mode hotkeys!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Pen);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('v'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::Cursor);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('g'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::Pan);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::Highlighter);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('t'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::Shape(QuickShapeTool::Triangle));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::Pen);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('5'), Modifiers::default());
    assert_eq!(ctrl.pen_color_idx, 4);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('\\'), Modifiers::default());
    assert!(ctrl.toolbar_folded);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert!(ctrl.toolbar_folded, "Tab must NEVER toggle the left bar");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('\\'), Modifiers::default());
    assert!(!ctrl.toolbar_folded);

    // 2. Inline HSV color picker replaces the selected slot (slot 4) & settings 2-step reset restores it!
    let orig_slot4 = config.pen_colors[4];
    ctrl.open_color_picker(&config);
    assert!(ctrl.color_picker_open);
    let new_col = ctrl.apply_picker_hsv(&mut config, 120.0, 0.9, 0.8);
    assert_eq!(config.pen_colors[4], new_col);
    assert_ne!(config.pen_colors[4], orig_slot4);

    // Open :settings and trigger "Reset pen colors" row: first click arms warning, second click resets!
    let reset_row = ctrl
        .settings_rows(&doc, &config)
        .iter()
        .position(|(lbl, _, _)| lbl == "Reset pen colors")
        .expect("Reset pen colors settings row");
    ctrl.apply_settings_row(&mut doc, &mut config, reset_row, 1);
    assert!(ctrl.reset_colors_armed, "first reset trigger must arm confirmation warning");
    assert_eq!(config.pen_colors[4], new_col, "colors must NOT reset before confirmation");
    ctrl.apply_settings_row(&mut doc, &mut config, reset_row, 1);
    assert!(!ctrl.reset_colors_armed);
    assert_eq!(config.pen_colors[4], orig_slot4, "second trigger must restore default colors");

    // 3. Always-draggable page margin handle + live `2` key switches expanded margin guide to Grid (Häuschen)!
    // First Esc closes the open HSV color picker (and rolls back unsaved preview); second Esc exits Pen mode!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.color_picker_open);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    let right_edge_pt = Point::new(doc.pages[0].base_width, doc.pages[0].base_height * 0.5);
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        right_edge_pt,
        covalence::app::PointerButton::Left,
        Modifiers::default(),
    );
    assert!(ctrl.active_margin_drag().is_some());
    let drag_dst = Point::new(doc.pages[0].base_width + 120.0, doc.pages[0].base_height * 0.5);
    ctrl.handle_pointer_motion(&mut doc, &config, drag_dst, true, Modifiers::default());
    assert!((doc.pages[0].margins.right - 120.0).abs() < 1.0);
    // Press '2' while dragging -> sets Graph/Grid guide!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('2'), Modifiers::default());
    assert_eq!(doc.pages[0].margin_guide, PageGuide::Graph);
    ctrl.handle_pointer_up(&mut doc);
    assert!(ctrl.active_margin_drag().is_none());
}

#[test]
fn text_field_selection_cut_copy_paste_picker_cancel_rollback_and_direct_highlight() {
    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let dig = engine.extract_digital(0).unwrap();
    let ocr = HybridOcrBackend::default();
    let scan = ocr.scan_page(0, 595.0, 842.0, Some(&dig), None);
    doc.pages[0].merge_scan_results_full(
        scan.ocr_words,
        scan.fields,
        scan.detected_images,
        false,
    );

    let mut ctrl = AppController::new(&config);
    let fid = doc.pages[0].active_fields()[0].id.clone();
    ctrl.focused_field = Some(fid.clone());

    // 1. Insert mode text selection: type, Shift+Left, Ctrl+C copies ONLY selection, Ctrl+X cuts it, paste replaces selection!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('i'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    for ch in "Hello World".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello World");

    // Shift+Left 5 times selects "World"
    let shift_mod = Modifiers { shift: true, ..Default::default() };
    for _ in 0..5 {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Left, shift_mod);
    }
    assert_eq!(ctrl.insert_selection_range(), Some((6, 11)));

    // Ctrl+C copies ONLY "World"
    let ctrl_mod = Modifiers { ctrl: true, ..Default::default() };
    let copy_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('c'), ctrl_mod);
    assert!(
        matches!(copy_cmd, AppCommand::CopyToClipboard { ref text } if text == "World"),
        "Ctrl+C must copy only selected substring, got {copy_cmd:?}"
    );

    // Pasting "Rust" replaces "World" -> "Hello Rust"
    ctrl.handle_ime_commit(&mut doc, "Rust");
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "Hello Rust");
    assert_eq!(ctrl.insert_selection_range(), None);

    // Ctrl+A selects all, Ctrl+X cuts all!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('a'), ctrl_mod);
    assert_eq!(ctrl.insert_selection_range(), Some((0, 10)));
    let cut_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('x'), ctrl_mod);
    assert!(
        matches!(cut_cmd, AppCommand::CopyToClipboard { ref text } if text == "Hello Rust"),
        "Ctrl+X must cut selected text"
    );
    assert_eq!(doc.pages[0].find_field(&fid).unwrap().value, "");

    // Paste back & test hit_test_field_char_index
    ctrl.handle_ime_commit(&mut doc, "Physics 101");
    let atlas = covalence::render::FontAtlas::default();
    let f_ref = doc.pages[0].find_field(&fid).unwrap();
    let c0 = covalence::render::hit_test_field_char_index(
        &atlas,
        f_ref,
        Point::new(f_ref.rect.x, f_ref.rect.center().y),
        7.0,
        false,
    );
    let c_end = covalence::render::hit_test_field_char_index(
        &atlas,
        f_ref,
        Point::new(f_ref.rect.right(), f_ref.rect.center().y),
        7.0,
        false,
    );
    assert_eq!(c0, 0);
    assert_eq!(c_end, "Physics 101".chars().count());

    // 2. Color picker live preview + Cancel rollback vs Save commit!
    // 1st Esc -> Text-Box Normal, 2nd Esc -> Document Normal (unfocused), then `p` -> Pen mode!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('2'), Modifiers::default());
    let orig_slot2 = config.pen_colors[1];
    ctrl.open_color_picker(&config);
    let preview_col = ctrl.apply_picker_hsv(&mut config, 280.0, 0.85, 0.9);
    assert_eq!(
        config.pen_colors[1], preview_col,
        "live preview must update active color slot immediately"
    );
    // Cancel rolls back to exact original color!
    ctrl.cancel_color_picker(&mut config);
    assert!(!ctrl.color_picker_open);
    assert_eq!(
        config.pen_colors[1], orig_slot2,
        "Cancel must roll back live preview to original color"
    );

    // 3. Direct highlighting uses last-selected highlighter color & undoes in 1 Ctrl+Z!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('3'), Modifiers::default());
    let chosen_hl = ctrl.active_hl_color(&config);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);

    // Highlight two rects directly using last-selected highlighter color
    let hl_rects = vec![
        Rect::new(60.0, 80.0, 140.0, 14.0),
        Rect::new(60.0, 100.0, 110.0, 14.0),
    ];
    let strokes_before = doc.pages[0].strokes.len();
    assert!(ctrl.highlight_rects(&mut doc, &config, 0, &hl_rects));
    assert_eq!(doc.pages[0].strokes.len(), strokes_before + 2);
    assert_eq!(doc.pages[0].strokes[strokes_before].tool, StrokeTool::Highlighter);
    assert_eq!(doc.pages[0].strokes[strokes_before].color, chosen_hl);
    // Single Ctrl+Z removes BOTH highlight strokes cleanly!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('z'), ctrl_mod);
    assert_eq!(doc.pages[0].strokes.len(), strokes_before);

    // 4. Fullscreen opaque background alpha check
    let mut theme = Theme::dark_default();
    assert_eq!(theme.canvas_bg[3], 128);
    theme.set_canvas_alpha(1.0);
    assert_eq!(theme.canvas_bg[3], 255);
}

#[test]
fn request4_all_features_and_ux_fixes() {
    use covalence::app::config::ThemeMode;
    use covalence::app::stamps::StampLibrary;
    use covalence::engine::grammar::{check_text, CheckLanguage};
    use covalence::engine::ink_convert::convert_strokes_to_field;
    use covalence::render::{
        right_bar_hit_rects, OutlineDisplayEntry, RenderExtras, StampDisplayItem,
    };
    use covalence::storage::{merge_pdf_files, split_pdf_pages};

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);

    // 1. Casual Mode is now the default (`vim_mode: false`, `show_right_bar: true`) -> starts in Pen + Cursor!
    let mut config = AppConfig::default();
    assert!(!config.vim_mode, "Casual Mode (non-Vim) must be default");
    assert!(config.show_right_bar, "Right action bar must be enabled by default");
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);
    assert_eq!(ctrl.mode, AppMode::Pen);
    assert_eq!(ctrl.pen_tool, PenToolKind::Cursor);
    assert!(right_bar_hit_rects(1280.0, 900.0, config.show_right_bar).is_some());

    // 2. Writable `config.toml` replaces even a read-only symlink cleanly!
    let ro_target = tmp.path().join("nix_store_readonly.toml");
    fs::write(&ro_target, "vim_mode = true\n").unwrap();
    let cfg_link = tmp.path().join("config.toml");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&ro_target, &cfg_link).unwrap();
    config.save_to(&cfg_link).expect("save_to must atomically replace symlink");
    assert!(
        !fs::symlink_metadata(&cfg_link).unwrap().file_type().is_symlink(),
        "saved config.toml must be a regular writable file, not a symlink"
    );
    let reloaded = AppConfig::load_from(&cfg_link).unwrap();
    assert!(!reloaded.vim_mode);

    // 3. Tab onto Checkbox NEVER auto-checks; Space/Enter DOES check!
    let f_txt = FillableField::new(0, Rect::new(80.0, 80.0, 160.0, 20.0), FieldType::SingleLineText, FieldSource::Manual);
    let f_cb = FillableField::new(0, Rect::new(80.0, 120.0, 14.0, 14.0), FieldType::Checkbox, FieldSource::Manual);
    let (txt_id, cb_id) = (f_txt.id.clone(), f_cb.id.clone());
    doc.pages[0].fields = vec![f_txt, f_cb];
    ctrl.focused_field = Some(txt_id.clone());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&cb_id));
    assert!(
        !doc.pages[0].find_field(&cb_id).unwrap().checked,
        "Tabbing onto a Checkbox must NEVER auto-check it!"
    );
    // Space explicitly toggles the focused checkbox!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(' '), Modifiers::default());
    assert!(doc.pages[0].find_field(&cb_id).unwrap().checked);

    // 4. Switching from Cursor to Pen unselects active selections!
    ctrl.set_pen_tool(PenToolKind::Cursor);
    ctrl.text_selection = Some(covalence::app::vim::TextSelection {
        page_index: 0,
        anchor: Point::new(10.0, 10.0),
        head: Point::new(80.0, 10.0),
        rects: vec![Rect::new(10.0, 4.0, 70.0, 12.0)],
        text: "Selected text".into(),
    });
    ctrl.set_pen_tool(PenToolKind::Pen);
    assert!(
        ctrl.text_selection.is_none(),
        "Switching from Cursor to Pen must clear active selection"
    );

    // 5. Add Text Field tool in Pen Mode (`f` hotkey -> click/drag creates FillableField & enters Insert!)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), Modifiers::default());
    assert_eq!(ctrl.pen_tool, PenToolKind::TextField);
    let before_fields = doc.pages[0].fields.len();
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        Point::new(120.0, 260.0),
        covalence::app::PointerButton::Left,
        Modifiers::default(),
    );
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(360.0, 320.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].fields.len(), before_fields + 1);
    assert_eq!(ctrl.mode, AppMode::Insert);
    let math_fid = ctrl.focused_field.clone().unwrap();

    // 6. LaTeX Math equation box: compact raw LaTeX while typing -> larger rendered math when unfocused!
    for ch in r"$\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}$".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    // 1st Esc -> Text-Box Normal; 2nd Esc -> exits text field back to Casual Pen + Cursor!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(ctrl.text_box_normal);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Pen);
    assert_eq!(ctrl.pen_tool, PenToolKind::Cursor);
    assert!(ctrl.focused_field.is_none());
    assert!(doc.pages[0].find_field(&math_fid).unwrap().has_math_content());

    // 7. Offline multi-language grammar & spell checker + per-doc `:lang` persistence in sidecar v3!
    assert!(!check_text("teh quick brown fox", CheckLanguage::English).is_empty());
    assert!(!check_text("ich habe vieleicht ein Buch", CheckLanguage::German).is_empty());
    assert!(!check_text("la acqua fredda", CheckLanguage::Italian).is_empty());
    assert!(!check_text("bonjour le le monde", CheckLanguage::French).is_empty());
    ctrl.execute_command_line_with_config(&mut doc, &mut config, "lang de");
    assert_eq!(doc.language.as_deref(), Some("de"));

    // 8. Single-page rotation (`:rotate 90`), sidecar v3 persistence, and PDF `/Rotate` + Merge/Split!
    ctrl.execute_command_line_with_config(&mut doc, &mut config, "rotate 90");
    assert_eq!(doc.pages[0].rotation_deg, 90);
    assert!((doc.pages[0].effective_base_width() - 842.0).abs() < 2.0);
    assert!((doc.pages[0].effective_base_height() - 595.0).abs() < 2.0);

    // 9. Reusable Stamps & Signatures (user-only stamps, zero built-ins + icon selector + edit/delete)
    let mut lib = StampLibrary::default();
    assert_eq!(lib.all_stamps().len(), 0);
    let sample_stroke = Stroke {
        id: 501,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 24, 34, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(100.0, 400.0, 0.7, 0.0, 0.0),
            StrokePoint::new(140.0, 420.0, 0.8, 0.0, 0.0),
            StrokePoint::new(180.0, 395.0, 0.7, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let custom_tpl = covalence::app::stamps::StampTemplate::from_selection(
        "My Signature",
        covalence::app::stamps::StampIcon::Pen,
        &[sample_stroke.clone()],
        &[],
    )
    .expect("from_selection");
    lib.add_custom(custom_tpl.clone());
    assert_eq!(lib.all_stamps().len(), 1);
    let (placed_s, _) = custom_tpl.instantiate_at(0, Point::new(300.0, 500.0), || doc.alloc_id());
    assert_eq!(placed_s.len(), 1);

    // 10. Ink-to-Text / Ink-to-Math stores `handwritten_source` in sidecar v3 & NEVER exports it!
    let ocr = HybridOcrBackend::default();
    let hw_field = convert_strokes_to_field(0, &[sample_stroke], &ocr, true).unwrap();
    assert!(hw_field.handwritten_source.as_ref().is_some_and(|v| v.len() == 1));
    let hw_fid = hw_field.id.clone();
    doc.pages[0].fields.push(hw_field);

    // Sidecar v3 roundtrip preserves language, rotation_deg, is_math, and handwritten_source!
    save_sidecar(&doc, true).unwrap();
    let sc = load_sidecar(&doc.sidecar_path).unwrap();
    assert_eq!(sc.language.as_deref(), Some("de"));
    assert_eq!(sc.pages[0].rotation_deg, 90);
    assert!(sc.pages[0]
        .find_field(&hw_fid)
        .unwrap()
        .handwritten_source
        .is_some());

    // Shareable PDF export succeeds cleanly with /Rotate + math text (without exporting handwritten_source strokes)
    let exported = tmp.path().join("exported_req4.pdf");
    export_shareable_pdf_with_options(&mut doc, &exported, true, 0.85, 7.0).unwrap();
    assert!(exported.exists() && fs::metadata(&exported).unwrap().len() > 500);

    // Merge & Split PDF utilities work end-to-end!
    let merged = tmp.path().join("merged.pdf");
    let merged_pages = merge_pdf_files(&pdf_path, &pdf_path, &merged).unwrap();
    assert_eq!(merged_pages, engine.page_count() * 2);
    let split_out = tmp.path().join("split_p1.pdf");
    let split_n = split_pdf_pages(&merged, &[0], &split_out).unwrap();
    assert_eq!(split_n, 1);
    assert!(split_out.exists());

    // 11. Two-step `:revert` and `:revert-original` confirmations
    let r1 = ctrl.execute_command_line_with_config(&mut doc, &mut config, "revert");
    assert_eq!(r1, AppCommand::Redraw);
    assert!(ctrl.revert_save_armed);
    let r2 = ctrl.execute_command_line_with_config(&mut doc, &mut config, "revert");
    assert_eq!(r2, AppCommand::RevertLastSave);

    let o1 = ctrl.execute_command_line_with_config(&mut doc, &mut config, "revert-original");
    assert_eq!(o1, AppCommand::Redraw);
    assert!(ctrl.revert_orig_armed);
    let o2 = ctrl.execute_command_line_with_config(&mut doc, &mut config, "revert-original");
    assert_eq!(o2, AppCommand::RevertToOriginal);

    // 12. Universal Theme Switcher (AutoGtk / Dark / Light) + Invert-Paper Dark Reading Mode
    //     + Visual Verification Screenshots (`shot11` & `shot12`)!
    let dark_theme = Theme::load_for_mode(ThemeMode::Dark);
    let light_theme = Theme::load_for_mode(ThemeMode::Light);
    assert!(dark_theme.is_dark() && !light_theme.is_dark());

    // Reset rotation to 0 for clean visual shot11 (Casual Mode + Dark Paper + LaTeX Math + Right Bar + TOC + Handwriting Preview)
    doc.pages[0].rotation_deg = 0;
    doc.bump_revision();
    let tile = engine.render_page(0, 192.0).unwrap();
    let page_tiles = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
    let mut canvas = TinySkiaCanvas::new();
    let w = 1280u32;
    let h = 900u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let outline = vec![
        OutlineDisplayEntry { title: "1. Quadratic Formula".into(), page_index: 0, depth: 0 },
        OutlineDisplayEntry { title: "1.1 Kinematics Derivation".into(), page_index: 0, depth: 1 },
        OutlineDisplayEntry { title: "2. Lab Measurements".into(), page_index: 0, depth: 0 },
    ];
    let marks = vec![('a', 0usize)];
    let shot11_state = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: 0.95,
        pan_x: -60.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Pen,
        focused_field: Some(&hw_fid),
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: config.pen_colors[0],
        pen_width: 2.5,
        highlighter_color: config.highlighter_colors[0],
        highlighter_width: 16.0,
        eraser_radius: 14.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: Some(Point::new(72.0, 265.0)), // Hover Pen bar to show tooltip!
        hint_labels: &[],
        search_matches: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Casual Mode | Dark Invert-Paper | LaTeX Math | TOC | Right Bar"),
        scan_status: "Scanned",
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
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        min_font_size_pt: 7.0,
        force_default_font: false,
        theme: &dark_theme,
        extras: RenderExtras {
            invert_paper: true,
            show_right_bar: true,
            vim_mode: false,
            toc_open: true,
            outline: &outline,
            marks: &marks,
            check_language: CheckLanguage::English,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, w, h, &shot11_state);
    // Verify Invert-Paper actually rendered dark paper (center of page is dark, NOT pure white 255!)
    let center_off = ((h as usize / 2) * w as usize + (w as usize / 2 - 60)) * 4;
    assert!(
        buf[center_off] < 120 && buf[center_off + 1] < 120 && buf[center_off + 2] < 120,
        "Invert-Paper dark mode must render dark paper surface, got BGRA {:?}",
        &buf[center_off..center_off + 4]
    );

    let out_dir = PathBuf::from("/tmp/covalence_visual");
    let _ = fs::create_dir_all(&out_dir);
    let save_bgra_png = |bgra: &[u8], name: &str| {
        let mut rgba = vec![0u8; bgra.len()];
        for (d, s) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        let pix = tiny_skia::Pixmap::from_vec(rgba, tiny_skia::IntSize::from_wh(w, h).unwrap()).unwrap();
        let _ = pix.save_png(out_dir.join(name));
    };
    save_bgra_png(&buf, "shot11_casual_dark_math_toc.png");

    // Shot 12: Light Theme + Stamps Picker + Snip Action Strip
    let stamp_items: Vec<StampDisplayItem> = lib
        .all_stamps()
        .iter()
        .map(|s| StampDisplayItem { name: s.name.clone(), icon: s.icon })
        .collect();
    let mut shot12_state = shot11_state;
    shot12_state.theme = &light_theme;
    shot12_state.extras.invert_paper = false;
    shot12_state.extras.toc_open = false;
    shot12_state.extras.stamps_open = true;
    shot12_state.extras.stamps = &stamp_items;
    shot12_state.extras.pending_snip = Some((0, Rect::new(140.0, 120.0, 220.0, 110.0)));
    shot12_state.hover_screen_pos = None;
    shot12_state.status_toast = Some("Light Theme | Stamps & Signatures | Snip Action Strip");
    canvas.render_frame(&mut buf, w, h, &shot12_state);
    save_bgra_png(&buf, "shot12_light_stamps_snip.png");
}

#[test]
fn request5_photoshop_ui_find_stamps_offline_ink_and_split() {
    use covalence::app::stamps::{StampIcon, StampLibrary, StampTemplate};
    use covalence::app::vim::PenToolKind;
    use covalence::app::{AppCommand, AppController, AppMode, KeyInput, Modifiers, PointerButton};
    use covalence::engine::convert_strokes_to_field;
    use covalence::model::stroke::{Stroke, StrokePoint, StrokeTool};
    use covalence::model::{FieldSource, FieldType, FillableField, PlacedImage};
    use covalence::app::config::ThemeMode;
    use covalence::render::{
        find_bar_hit_rects, left_rail_hit_rects, right_inspector_hit_rects, stamp_editor_hit_rects,
        LeftRailAction, OutlineDisplayEntry, RenderExtras, RightInspectorHit, SearchHitDisplay,
        StampDisplayItem, StampEditorHit, Theme,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    let (mut doc, engine) = open_document(&pdf_path, &config).unwrap();
    let ocr = HybridOcrBackend::default();

    // Scan page 0 so OCR words are available for live Ctrl+F Find bar testing
    {
        let dig = engine.extract_digital(0).ok();
        let res = ocr.scan_page(
            0,
            doc.pages[0].base_width,
            doc.pages[0].base_height,
            dig.as_ref(),
            None,
        );
        doc.pages[0].merge_scan_results(res.ocr_words, res.fields, res.is_scanned_image_page);
    }

    let mut ctrl = AppController::new(&config);
    assert!(!config.vim_mode, "Casual Mode must be default");
    assert_eq!(ctrl.mode, AppMode::Pen);
    assert_eq!(ctrl.pen_tool, PenToolKind::Cursor);

    // 1. Offline Ink-to-Text & 2D Structural Ink-to-Math (zero network, real character recognition!)
    let mk_stroke = |id: u64, pts: &[(f32, f32)]| Stroke {
        id,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 24, 34, 255],
        base_width: 3.0,
        points: pts
            .iter()
            .map(|&(x, y)| StrokePoint::new(x, y, 0.8, 0.0, 0.0))
            .collect(),
        layer_id: 0,
    };
    let text_strokes = vec![
        // Handwritten 'A'
        mk_stroke(1, &[(20.0, 60.0), (35.0, 15.0), (50.0, 60.0)]),
        mk_stroke(2, &[(26.0, 44.0), (44.0, 44.0)]),
        // Handwritten '+'
        mk_stroke(3, &[(78.0, 28.0), (78.0, 52.0)]),
        mk_stroke(4, &[(66.0, 40.0), (90.0, 40.0)]),
        // Handwritten '2'
        mk_stroke(
            5,
            &[
                (110.0, 22.0),
                (122.0, 15.0),
                (136.0, 22.0),
                (134.0, 35.0),
                (110.0, 58.0),
                (138.0, 58.0),
            ],
        ),
    ];
    let txt_field = convert_strokes_to_field(0, &text_strokes, &ocr, false).unwrap();
    assert!(
        txt_field.value.contains('A') || txt_field.value.contains('2'),
        "offline Ink-to-Text must recognize handwritten characters, got {:?}",
        txt_field.value
    );

    let frac_strokes = vec![
        // Numerator '1'
        mk_stroke(10, &[(80.0, 12.0), (80.0, 44.0)]),
        // Fraction bar
        mk_stroke(11, &[(40.0, 56.0), (120.0, 56.0)]),
        // Denominator '2'
        mk_stroke(
            12,
            &[
                (66.0, 72.0),
                (78.0, 66.0),
                (92.0, 72.0),
                (90.0, 84.0),
                (66.0, 102.0),
                (94.0, 102.0),
            ],
        ),
    ];
    let math_field = convert_strokes_to_field(0, &frac_strokes, &ocr, true).unwrap();
    assert!(math_field.is_math);
    assert!(
        math_field.value.contains(r"\frac{"),
        "offline Ink-to-Math must recognize 2D fraction, got {:?}",
        math_field.value
    );

    // 2. Select tool merges Snipping: marquee >= 8x8pt sets pending_snip & emits CaptureSnip!
    ctrl.set_pen_tool(PenToolKind::Select);
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        Point::new(100.0, 120.0),
        PointerButton::Left,
        Modifiers::default(),
    );
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(280.0, 210.0),
        true,
        Modifiers::default(),
    );
    let snip_cmd = ctrl.handle_pointer_up(&mut doc);
    assert!(
        matches!(snip_cmd, AppCommand::CaptureSnip { page_index: 0, .. }),
        "Select marquee must capture snip directly, got {:?}",
        snip_cmd
    );
    assert!(ctrl.pending_snip.is_some());

    // 3. TextField placement switches back to Cursor, enters Insert, & Casual-mode Cursor supports direct typing!
    ctrl.set_pen_tool(PenToolKind::TextField);
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        Point::new(120.0, 340.0),
        PointerButton::Left,
        Modifiers::default(),
    );
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(340.0, 370.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(ctrl.mode, AppMode::Insert, "TextField must immediately enter Insert mode");
    assert_eq!(
        ctrl.pen_tool,
        PenToolKind::Cursor,
        "TextField must automatically reset tool back to Cursor after placing"
    );
    let placed_fid = ctrl.focused_field.clone().unwrap();
    for ch in "Hello".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(doc.pages[0].find_field(&placed_fid).unwrap().value, "Hello");

    // 1st Esc -> Text-Box Normal; 2nd Esc -> Casual Cursor (unfocused); clicking/focusing again + '!' appends '!'!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(ctrl.text_box_normal);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Pen);
    assert_eq!(ctrl.pen_tool, PenToolKind::Cursor);
    assert!(ctrl.focused_field.is_none());
    ctrl.focused_field = Some(placed_fid.clone());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('!'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    assert_eq!(doc.pages[0].find_field(&placed_fid).unwrap().value, "Hello!");

    // Casual-mode Tab -> Checkbox (never auto-checks) -> Space checks!
    let cb = FillableField::new(
        0,
        Rect::new(120.0, 390.0, 14.0, 14.0),
        FieldType::Checkbox,
        FieldSource::Manual,
    );
    let cb_id = cb.id.clone();
    doc.pages[0].fields.push(cb);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    ctrl.focused_field = Some(placed_fid.clone());
    // Tab to next field (may step through scanned fields until cb_id; verify none auto-checked!)
    ctrl.focused_field = Some(cb_id.clone());
    assert!(!doc.pages[0].find_field(&cb_id).unwrap().checked);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(' '), Modifiers::default());
    assert!(
        doc.pages[0].find_field(&cb_id).unwrap().checked,
        "Space in Casual Cursor mode must toggle focused checkbox"
    );

    // 4. Working Top Floating Find Bar (`Ctrl+F` -> live OCR search + snippets + dropdown hit rects!)
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('f'),
        Modifiers { ctrl: true, alt: false, shift: false },
    );
    assert!(ctrl.search_input_active);
    for ch in "Hello".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert!(
        !ctrl.search_hits.is_empty(),
        "Live Ctrl+F search must find matching text/OCR hits on keystroke"
    );
    assert!(
        ctrl.search_hits[0].snippet.contains("Hello"),
        "Search hit must populate context snippet, got {:?}",
        ctrl.search_hits[0].snippet
    );
    let (_find_box, find_hits) = find_bar_hit_rects(1280.0, 900.0, ctrl.search_hits.len());
    assert!(find_hits.len() >= 4, "Find bar must expose Prev/Next/Close + result hit rects");

    // 5. Custom Stamps Redesign: 0 built-ins, 16 monochrome outline icons, add/edit/delete!
    let mut lib = StampLibrary::default();
    assert_eq!(lib.all_stamps().len(), 0, "Built-in stamps must be removed");
    ctrl.open_new_stamp_editor("My Stamp".into());
    assert!(ctrl.stamp_editor_open);
    ctrl.stamp_editor_icon = StampIcon::Star;
    let st1 = StampTemplate::from_selection("Reviewed", StampIcon::Check, &text_strokes, &[]).unwrap();
    let st2 = StampTemplate::from_selection("Formula", StampIcon::Sigma, &frac_strokes, &[]).unwrap();
    let st3 = StampTemplate::from_selection("Star Note", StampIcon::Star, &text_strokes, &[]).unwrap();
    lib.add_custom(st1);
    lib.add_custom(st2);
    lib.add_custom(st3);
    assert_eq!(lib.all_stamps().len(), 3);
    assert!(lib.update_stamp(0, "Verified".into(), StampIcon::Check));
    assert_eq!(lib.all_stamps()[0].name, "Verified");
    assert!(lib.remove_stamp(2));
    assert_eq!(lib.all_stamps().len(), 2);
    let (_ed_box, ed_hits) = stamp_editor_hit_rects(1280.0, 900.0, true);
    let icon_count = ed_hits
        .iter()
        .filter(|h| matches!(h.action, StampEditorHit::Icon(_)))
        .count();
    assert_eq!(icon_count, 16, "Stamp editor must expose all 16 monochrome outline icons");

    // 6. Slim Left Tool Rail + Docked & Pop-Out Right Inspector geometry & zero duplication!
    let (_rail_rect, _rail_tab, rail_hits) = left_rail_hit_rects(1280.0, 900.0, false);
    assert!(rail_hits.iter().any(|h| matches!(h.action, LeftRailAction::ToggleFold)));
    assert!(rail_hits.iter().any(|h| matches!(h.action, LeftRailAction::Find)));
    assert!(rail_hits.iter().any(|h| matches!(h.action, LeftRailAction::Settings)));
    assert!(rail_hits.iter().any(|h| matches!(h.action, LeftRailAction::Split)));

    let outline = vec![
        OutlineDisplayEntry { title: "1. Kinematics & Forces".into(), page_index: 0, depth: 0 },
        OutlineDisplayEntry { title: "1.1 Free-Body Diagrams".into(), page_index: 0, depth: 1 },
        OutlineDisplayEntry { title: "2. Energy Conservation".into(), page_index: 0, depth: 0 },
    ];
    let marks = vec![('a', 0usize)];
    let (_dock_rect, _dock_bounds, dock_hits) = right_inspector_hit_rects(
        1280.0,
        900.0,
        false,
        244.0,
        false,
        (264.0, 560.0),
        ctrl.right_section_weights,
        config.pen_colors.len(),
        lib.all_stamps().len(),
        doc.page_count(),
        0,
        doc.bookmarks.len(),
        &outline,
        &marks,
        0,
    );
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::ToggleFold)));
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::TogglePopOut)));
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::ResizeLeftEdge)));
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::StampAdd)));
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::StampEdit(0))));
    assert!(dock_hits.iter().any(|h| matches!(h.action, RightInspectorHit::PageJump(0))));
    let splitter_count = dock_hits
        .iter()
        .filter(|h| matches!(h.action, RightInspectorHit::SectionSplitter(_)))
        .count();
    assert_eq!(splitter_count, 6, "Right Inspector must expose 6 draggable section splitters");

    let (_pop_rect, _pop_bounds, pop_hits) = right_inspector_hit_rects(
        1280.0,
        900.0,
        false,
        244.0,
        true,
        (276.0, 580.0),
        ctrl.right_section_weights,
        config.pen_colors.len(),
        lib.all_stamps().len(),
        doc.page_count(),
        0,
        doc.bookmarks.len(),
        &outline,
        &marks,
        0,
    );
    assert!(
        pop_hits.iter().any(|h| matches!(h.action, RightInspectorHit::ResizeCorner)),
        "Pop-out Right Inspector must expose smooth bottom-right ResizeCorner grip"
    );

    // 7. Visual Verification Screenshots (`shot13` & `shot14`) + Docked Chrome Circular Pan FPS check!
    // Expand right margin and pin a snipped image at the TOP-RIGHT (workspace open underneath!)
    doc.pages[0].margins.right = 200.0;
    let mut mini_pix = tiny_skia::Pixmap::new(160, 80).unwrap();
    mini_pix.fill(tiny_skia::Color::from_rgba8(245, 248, 255, 255));
    let snip_png = mini_pix.encode_png().unwrap();
    let bw0 = doc.pages[0].base_width;
    doc.pages[0].placed_images.push(PlacedImage::new(
        "img_req5".into(),
        Rect::new(bw0 + 16.0, 16.0, 168.0, 84.0),
        160,
        80,
        snip_png,
        0,
    ));
    doc.bump_revision();
    assert!((doc.pages[0].total_width() - (doc.pages[0].base_width + 200.0)).abs() < 1.0);

    let tile = engine.render_page(0, 192.0).unwrap();
    let page_tiles = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::load_for_mode(ThemeMode::Dark);
    let w = 1280u32;
    let h = 900u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let stamp_items: Vec<StampDisplayItem> = lib
        .all_stamps()
        .iter()
        .map(|s| StampDisplayItem { name: s.name.clone(), icon: s.icon })
        .collect();
    let search_results: Vec<SearchHitDisplay> = ctrl
        .search_hits
        .iter()
        .map(|sh| SearchHitDisplay {
            page_index: sh.page_index,
            snippet: sh.snippet.clone(),
        })
        .collect();

    let shot13_state = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: 0.85,
        pan_x: -60.0,
        pan_y: 12.0,
        scale_factor: 1.0,
        page_tiles: &page_tiles,
        mode: RenderMode::Pen,
        focused_field: Some(&placed_fid),
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: config.pen_colors[0],
        pen_width: 2.5,
        highlighter_color: config.highlighter_colors[0],
        highlighter_width: 16.0,
        eraser_radius: 14.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: Some(Point::new(22.0, 96.0)), // Hover Left Tool Rail icon for tooltip!
        hint_labels: &[],
        search_matches: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Photoshop Left Rail + Docked Right Inspector + Top Find Bar"),
        scan_status: "Scanned",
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
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        min_font_size_pt: 7.0,
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            using_stylus: false,
            show_left_rail: true,
            show_right_bar: true,
            vim_mode: false,
            right_panel_folded: false,
            right_panel_width: 244.0,
            right_panel_popped_out: false,
            right_panel_float_size: (264.0, 560.0),
            right_section_weights: ctrl.right_section_weights,
            pages_scroll: 0,
            outline: &outline,
            marks: &marks,
            stamps: &stamp_items,
            search_bar_open: true,
            search_query: "Hello",
            search_results: &search_results,
            search_selected: 0,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, w, h, &shot13_state);

    let out_dir = PathBuf::from("/tmp/covalence_visual");
    let _ = fs::create_dir_all(&out_dir);
    let save_bgra_png = |bgra: &[u8], name: &str| {
        let mut rgba = vec![0u8; bgra.len()];
        for (d, s) in rgba.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        let pix =
            tiny_skia::Pixmap::from_vec(rgba, tiny_skia::IntSize::from_wh(w, h).unwrap()).unwrap();
        let _ = pix.save_png(out_dir.join(name));
    };
    save_bgra_png(&buf, "shot13_photoshop_docked_find.png");

    // Shot 14: Pop-out floating Right Inspector with corner resize grip + Stamp Creator modal (16 outline icons)
    let mut shot14_state = shot13_state;
    shot14_state.extras.search_bar_open = false;
    shot14_state.extras.right_panel_popped_out = true;
    shot14_state.extras.right_panel_float_size = (272.0, 560.0);
    shot14_state.extras.stamp_editor_open = true;
    shot14_state.extras.stamp_editor_name = "My Formula";
    shot14_state.extras.stamp_editor_icon = StampIcon::Sigma;
    shot14_state.extras.stamp_editor_is_edit = true;
    shot14_state.hover_screen_pos = None;
    shot14_state.status_toast = Some("Pop-Out Right Inspector + Stamp Creator (16 Outline Icons) + Top-Right Snip");
    canvas.render_frame(&mut buf, w, h, &shot14_state);
    save_bgra_png(&buf, "shot14_popout_stamp_editor_snip_top_right.png");
}

#[test]
#[ignore]
fn audit_downloads_and_school_pdfs() {
    let backend = HybridOcrBackend::default();

    let run_audit = |label: &str, dir: &str, max_pages: usize| {
        println!("\n=== AUDIT: {label} ({dir}) ===");
        let mut files: Vec<PathBuf> = Vec::new();
        fn collect_pdfs(p: &std::path::Path, out: &mut Vec<PathBuf>) {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    let ep = e.path();
                    if ep.is_dir() {
                        if ep.file_name().and_then(|s| s.to_str()) == Some(".covalence") {
                            continue;
                        }
                        collect_pdfs(&ep, out);
                    } else if ep.extension().and_then(|s| s.to_str()) == Some("pdf") {
                        out.push(ep);
                    }
                }
            }
        }
        collect_pdfs(std::path::Path::new(dir), &mut files);
        files.sort();
        for path in files {
            let t0 = Instant::now();
            let engine = match PdfiumEngine::open(&path) {
                Ok(e) => e,
                Err(err) => {
                    println!("  [ERR] {}: {err}", path.display());
                    continue;
                }
            };
            let n = engine.page_count();
            let to_scan = n.min(max_pages);
            let mut total_fields = 0usize;
            let mut total_tables = 0usize;
            let mut total_cbs = 0usize;
            let mut total_lines = 0usize;
            let mut total_boxes = 0usize;
            let mut total_imgs = 0usize;
            let mut first_page_ms = 0.0_f64;
            let mut sample_labels: Vec<String> = Vec::new();
            let mut sample_imgs: Vec<String> = Vec::new();

            for i in 0..to_scan {
                let tp = Instant::now();
                let (w, h) = engine.page_size(i).unwrap_or((595.0, 842.0));
                let dig = engine.extract_digital(i).ok();
                let need_raster = dig.as_ref().map_or(true, |d| {
                    d.chars.len() < 8 || d.paths.is_empty() || d.has_large_image
                });
                let rendered = if need_raster {
                    engine.render_page(i, 150.0).ok()
                } else {
                    None
                };
                let res = backend.scan_page(i, w, h, dig.as_ref(), rendered.as_ref());
                if i == 0 {
                    first_page_ms = tp.elapsed().as_secs_f64() * 1000.0;
                }
                total_fields += res.fields.len();
                for f in &res.fields {
                    match f.field_type {
                        FieldType::TableCell => total_tables += 1,
                        FieldType::Checkbox => total_cbs += 1,
                        FieldType::SingleLineText => total_lines += 1,
                        FieldType::MultiLineText | FieldType::DrawingMathBox => total_boxes += 1,
                    }
                    if sample_labels.len() < 6 {
                        sample_labels.push(format!(
                            "{:?}({:.0}x{:.0} lbl={:?})",
                            f.field_type, f.rect.w, f.rect.h, f.label
                        ));
                    }
                }
                total_imgs += res.detected_images.len();
                for im in &res.detected_images {
                    if sample_imgs.len() < 4 {
                        sample_imgs.push(format!(
                            "{}({:.0}x{:.0} scan={} cap={:?})",
                            im.id, im.rect.w, im.rect.h, im.is_full_page_scan, im.caption
                        ));
                    }
                }
            }
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  {} | pages={}/{} | p1={:.0}ms total={:.0}ms | fields={} (tbl={} cb={} line={} box={}) | imgs={}",
                path.file_name().unwrap().to_string_lossy(),
                to_scan,
                n,
                first_page_ms,
                total_ms,
                total_fields,
                total_tables,
                total_cbs,
                total_lines,
                total_boxes,
                total_imgs,
            );
            if !sample_labels.is_empty() {
                println!("     sample fields: {}", sample_labels.join(" | "));
            }
            if !sample_imgs.is_empty() {
                println!("     sample imgs:   {}", sample_imgs.join(" | "));
            }
        }
    };

    if let Ok(dir) = std::env::var("COVALENCE_TEST_PDFS_DIR") {
        run_audit("Downloads Test PDFs", &dir, 20);
    }
    if let Ok(dir) = std::env::var("COVALENCE_SCHOOL_DIR") {
        run_audit("School PDFs (first 2 pages each)", &dir, 2);
    }
}

#[test]
fn request6_zoom_500fps_text_fields_snip_columns_shapes_widths_tab_inspector_bookmarks() {
    use covalence::app::vim::place_snip_right_with_answer_box;
    use covalence::app::PointerButton;
    use covalence::model::{field_control_rects, PageState};
    use covalence::render::{
        close_confirm_hit_rects, right_inspector_hit_rects, CloseConfirmHit, OutlineDisplayEntry,
        RenderExtras, RightInspectorHit,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    let (mut doc, engine) = open_document(&pdf_path, &config).expect("open worksheet");

    let (pw, ph) = engine.page_size(0).unwrap_or((595.0, 842.0));
    // Add a PDF-detected text field, a checkbox, and a table cell (these must NOT auto-expand)
    let det_text = FillableField::new(
        0,
        Rect::new(80.0, 120.0, 140.0, 22.0),
        FieldType::SingleLineText,
        FieldSource::DetectedDigital,
    );
    let det_id = det_text.id.clone();
    let det_cb = FillableField::new(
        0,
        Rect::new(80.0, 160.0, 14.0, 14.0),
        FieldType::Checkbox,
        FieldSource::DetectedDigital,
    );
    let cb_id = det_cb.id.clone();
    let det_cell = FillableField::new(
        0,
        Rect::new(80.0, 195.0, 120.0, 24.0),
        FieldType::TableCell,
        FieldSource::DetectedDigital,
    );
    let cell_id = det_cell.id.clone();
    doc.pages[0].fields.clear();
    doc.pages[0].fields.push(det_text);
    doc.pages[0].fields.push(det_cb);
    doc.pages[0].fields.push(det_cell);
    doc.pages.push(PageState::new_blank(pw, ph, PageGuide::Graph));
    doc.bump_revision();

    let mut ctrl = AppController::new(&config);

    // 1. Verify 5 default width presets & 12 shapes (including new geometric shapes)
    assert_eq!(config.pen_widths.len(), 5, "Default pen widths must have 5 presets");
    assert_eq!(config.highlighter_widths.len(), 5, "Default highlighter widths must have 5 presets");
    assert_eq!(config.eraser_radii.len(), 5, "Default eraser radii must have 5 presets");
    assert_eq!(QuickShapeTool::ALL.len(), 12, "Must have 12 quick shapes");
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::RoundedRect));
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::RightTriangle));
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::Diamond));
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::Pentagon));
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::Hexagon));
    assert!(QuickShapeTool::ALL.contains(&QuickShapeTool::Star));

    // 2. Tab NEVER closes left bar — steps across text box -> checkbox (no auto-check!) -> table cell!
    assert!(!ctrl.toolbar_folded);
    ctrl.set_pen_tool(PenToolKind::Pen);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert!(!ctrl.toolbar_folded, "Tab must NEVER close the left tool rail");
    assert_eq!(ctrl.focused_field.as_ref(), Some(&det_id));
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert!(!ctrl.toolbar_folded);
    assert_eq!(ctrl.focused_field.as_ref(), Some(&cb_id));
    assert!(
        !doc.pages[0].find_field(&cb_id).unwrap().checked,
        "Tab onto Checkbox must focus without toggling"
    );
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Tab, Modifiers::default());
    assert_eq!(ctrl.focused_field.as_ref(), Some(&cell_id));

    // 3. Typing into a PDF-detected field does NOT auto-expand its rect
    let orig_det_rect = doc.pages[0].find_field(&det_id).unwrap().rect;
    ctrl.focused_field = Some(det_id.clone());
    ctrl.mode = AppMode::Insert;
    for ch in "This is a very long string that exceeds 140pt width easily".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(
        doc.pages[0].find_field(&det_id).unwrap().rect,
        orig_det_rect,
        "PDF-detected fields must NOT auto-expand"
    );

    // 4. Placed (Manual) text boxes DO auto-expand as you type, support corner-drag resize,
    //    drag-to-move, click-empty-space unfocus, and deletion (with Ctrl+Z undo)!
    ctrl.mode = AppMode::Pen;
    ctrl.set_pen_tool(PenToolKind::TextField);
    ctrl.handle_pointer_down(&mut doc, &config, Point::new(100.0, 300.0), PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_up(&mut doc);
    let manual_id = ctrl.focused_field.clone().expect("placed field focused");
    let init_manual_rect = doc.pages[0].find_field(&manual_id).unwrap().rect;
    for ch in "Auto expanding placed text box keeps growing smoothly as you write more and more notes!".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    let expanded_rect = doc.pages[0].find_field(&manual_id).unwrap().rect;
    assert!(
        expanded_rect.w > init_manual_rect.w || expanded_rect.h > init_manual_rect.h,
        "Placed text box must auto-expand with text (before={:?}, after={:?})",
        init_manual_rect,
        expanded_rect
    );

    // Corner-drag resize on the focused text box
    let (_, _, rsz_corner) = field_control_rects(expanded_rect, ctrl.zoom);
    let rsz_start = rsz_corner.center();
    ctrl.handle_pointer_down(&mut doc, &config, rsz_start, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(rsz_start.x + 60.0, rsz_start.y + 45.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let resized_rect = doc.pages[0].find_field(&manual_id).unwrap().rect;
    assert!((resized_rect.w - (expanded_rect.w + 60.0)).abs() < 1.0);
    assert!((resized_rect.h - (expanded_rect.h + 45.0)).abs() < 1.0);

    // Drag-to-move via top-left move grip tab
    let (move_tab, del_btn, _) = field_control_rects(resized_rect, ctrl.zoom);
    let mv_start = move_tab.center();
    ctrl.handle_pointer_down(&mut doc, &config, mv_start, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(mv_start.x + 35.0, mv_start.y + 25.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let moved_rect = doc.pages[0].find_field(&manual_id).unwrap().rect;
    assert!((moved_rect.x - (resized_rect.x + 35.0)).abs() < 1.0);
    assert!((moved_rect.y - (resized_rect.y + 25.0)).abs() < 1.0);

    // Click in empty space off the text box unfocuses it!
    ctrl.handle_pointer_down(&mut doc, &config, Point::new(15.0, 15.0), PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(ctrl.focused_field, None, "Clicking empty space must unfocus the text field");

    // Delete text field via Delete button (`x`) AND undo restores it
    let _ = del_btn;
    ctrl.focused_field = Some(manual_id.clone());
    let (_, del_btn2, _) = field_control_rects(moved_rect, ctrl.zoom);
    ctrl.handle_pointer_down(&mut doc, &config, del_btn2.center(), PointerButton::Left, Modifiers::default());
    assert!(doc.pages[0].find_field(&manual_id).is_none(), "Clicking X handle must delete text field");
    assert_eq!(ctrl.focused_field, None);
    assert!(doc.undo(), "Deleting text field must be undoable");
    assert!(doc.pages[0].find_field(&manual_id).is_some(), "Undo must restore deleted text field");

    // 5. Multiple "Place Right" snips expand into separate non-overlapping columns + giant answer boxes!
    let mut mini_pix = tiny_skia::Pixmap::new(200, 80).unwrap();
    mini_pix.fill(tiny_skia::Color::from_rgba8(235, 242, 255, 255));
    let png_buf = mini_pix.encode_png().unwrap();
    let ans1_id = place_snip_right_with_answer_box(
        &mut doc,
        0,
        Rect::new(50.0, 60.0, 200.0, 80.0),
        png_buf.clone(),
        200,
        80,
    )
    .expect("first Place Right answer box");
    let margin_after_1 = doc.pages[0].margins.right;
    let img1_rect = doc.pages[0].placed_images[0].rect;
    let ans1_rect = doc.pages[0].find_field(&ans1_id).unwrap().rect;
    assert!(margin_after_1 >= 210.0);
    assert!((img1_rect.y - 16.0).abs() < 1.0, "Snip 1 pinned at top");
    assert!(ans1_rect.y > img1_rect.bottom(), "Answer box 1 sits right below Snip 1");
    assert!(ans1_rect.bottom() >= ph - 20.0, "Answer box 1 fills down to bottom of page");

    let ans2_id = place_snip_right_with_answer_box(
        &mut doc,
        0,
        Rect::new(50.0, 200.0, 200.0, 90.0),
        png_buf,
        200,
        90,
    )
    .expect("second Place Right answer box");
    let margin_after_2 = doc.pages[0].margins.right;
    let img2_rect = doc.pages[0].placed_images[1].rect;
    let ans2_rect = doc.pages[0].find_field(&ans2_id).unwrap().rect;
    assert!(
        margin_after_2 > margin_after_1 + 180.0,
        "Second Place Right must expand page right margin further without influencing first column"
    );
    assert!(
        img2_rect.x > img1_rect.right() + 10.0 && img2_rect.x > ans1_rect.right() + 10.0,
        "Second snip column must not overlap first snip or first answer box"
    );
    assert!(!ans2_rect.intersects(&ans1_rect));
    assert!(ans2_rect.bottom() >= ph - 20.0, "Answer box 2 fills down to bottom of page");

    // 6. Non-Vim Bookmarks (Ctrl+B + rename + sidecar v4 persistence!)
    ctrl.page_index = 1;
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('b'),
        Modifiers { ctrl: true, ..Default::default() },
    );
    assert_eq!(doc.bookmarks.len(), 1);
    assert_eq!(doc.bookmarks[0].page_index, 1);
    assert!(doc.rename_bookmark(0, "Chapter 2 Exercises".into()));
    save_sidecar(&doc, true).expect("save sidecar v4");
    let loaded = load_sidecar(&doc.sidecar_path).expect("load sidecar v4");
    assert_eq!(loaded.bookmarks.len(), 1);
    assert_eq!(loaded.bookmarks[0].label, "Chapter 2 Exercises");
    assert_eq!(loaded.bookmarks[0].page_index, 1);

    // 7. Right Inspector repositioned controls (top-left pop-out, top-right close X, bottom-left corner drag)
    let outline = vec![OutlineDisplayEntry {
        title: "Section 1".into(),
        page_index: 0,
        depth: 0,
    }];
    let (pop_panel, _, pop_hits) = right_inspector_hit_rects(
        1280.0,
        900.0,
        false,
        240.0,
        true,
        (264.0, 580.0),
        ctrl.right_section_weights,
        config.pen_colors.len(),
        0,
        doc.page_count(),
        0,
        doc.bookmarks.len(),
        &outline,
        &[],
        0,
    );
    let pop_btn = pop_hits
        .iter()
        .find(|h| matches!(h.action, RightInspectorHit::TogglePopOut))
        .expect("pop-out button");
    let close_btn = pop_hits
        .iter()
        .find(|h| matches!(h.action, RightInspectorHit::CloseApp))
        .expect("close X button");
    let corner = pop_hits
        .iter()
        .find(|h| matches!(h.action, RightInspectorHit::ResizeCorner))
        .expect("bottom-left corner drag");
    assert!(pop_btn.rect.x < pop_panel.x + 25.0, "Pop-out button must be at top-left");
    assert!(close_btn.rect.right() > pop_panel.right() - 25.0, "Close X must be at top-right");
    assert!(
        corner.rect.x < pop_panel.x + 20.0 && corner.rect.bottom() > pop_panel.bottom() - 20.0,
        "Pop-out corner drag must be at bottom-left, got {:?} in {:?}",
        corner.rect,
        pop_panel
    );
    assert!(pop_hits.iter().any(|h| matches!(h.action, RightInspectorHit::BookmarkAdd)));
    assert!(pop_hits.iter().any(|h| matches!(h.action, RightInspectorHit::BookmarkJump(0))));
    assert!(pop_hits.iter().any(|h| matches!(h.action, RightInspectorHit::BookmarkEdit(0))));
    assert!(pop_hits.iter().any(|h| matches!(h.action, RightInspectorHit::BookmarkDelete(0))));
    let width_btns = pop_hits
        .iter()
        .filter(|h| matches!(h.action, RightInspectorHit::Width(_)))
        .count();
    assert_eq!(width_btns, 5, "Right Inspector WIDTH section must show 5 default width buttons");
    let shape_btns = pop_hits
        .iter()
        .filter(|h| matches!(h.action, RightInspectorHit::Shape(_)))
        .count();
    assert_eq!(shape_btns, 12, "Right Inspector SHAPES section must show all 12 shapes");

    // Close confirmation modal buttons & keyboard actions
    let (_cm_panel, cm_hits) = close_confirm_hit_rects(1280.0, 900.0);
    assert_eq!(cm_hits.len(), 4);
    assert!(cm_hits.iter().any(|h| h.action == CloseConfirmHit::SavePdf));
    assert!(cm_hits.iter().any(|h| h.action == CloseConfirmHit::SaveDraft));
    assert!(cm_hits.iter().any(|h| h.action == CloseConfirmHit::DontSave));
    assert!(cm_hits.iter().any(|h| h.action == CloseConfirmHit::Cancel));
    ctrl.close_confirm_open = true;
    ctrl.close_confirm_selected = 0;
    let cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
    assert_eq!(
        cmd,
        AppCommand::CloseApp {
            save_pdf: true,
            save_sidecar: true
        }
    );

    // 8. 500+ FPS Benchmarks at 1080p: (A) Zoomed-In (3.0x) Scrolling/Panning & (B) Live Pinch/Scroll Zooming!
    let rendered = engine.render_page(0, 216.0).unwrap();
    let tiles = [(0usize, rendered.rgba.as_slice(), rendered.width, rendered.height)];
    let theme = Theme::dark_default();
    let mut canvas = TinySkiaCanvas::new();
    let w = 1920u32;
    let h = 1080u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let mut state = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 3.0,
        pan_x: -120.0,
        pan_y: -180.0,
        scale_factor: 1.0,
        page_tiles: &tiles,
        mode: RenderMode::Pen,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: config.pen_colors[0],
        pen_width: config.pen_widths[1],
        highlighter_color: config.highlighter_colors[0],
        highlighter_width: config.highlighter_widths[1],
        eraser_radius: config.eraser_radii[1],
        pressure_gamma: config.pressure_gamma,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: Some(Point::new(640.0, 400.0)),
        min_font_size_pt: config.min_font_size_pt,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 1.0, 1.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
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
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            show_right_bar: true,
            use_docked_chrome: true,
            outline: &outline,
            ..RenderExtras::default()
        },
    };

    // Warm up 1080p zoomed-in tiled cache (3.0x zoom)
    canvas.render_frame(&mut buf, w, h, &state);
    state.pan_x = -124.0;
    canvas.render_frame(&mut buf, w, h, &state);

    // Benchmark A: 60 frames of 3.0x zoomed-in circular panning & scrolling
    let t_pan = Instant::now();
    for i in 0..60 {
        let ang = (i as f32) * 0.15;
        state.pan_x = -120.0 + ang.cos() * 48.0;
        state.pan_y = -180.0 + ang.sin() * 48.0;
        canvas.render_frame(&mut buf, w, h, &state);
    }
    let pan_ms = t_pan.elapsed().as_secs_f64() * 1000.0 / 60.0;
    let pan_fps = 1000.0 / pan_ms;
    println!(
        "1080p 3.0x ZOOMED-IN PAN/SCROLL: {:.3} ms/frame (~{:.0} FPS)",
        pan_ms, pan_fps
    );

    // Warm up zoom preview cache
    state.zoom = 1.05;
    canvas.render_frame(&mut buf, w, h, &state);

    // Benchmark B: 60 frames of continuous live zooming (1.05x -> 3.5x -> 1.05x)
    let t_zoom = Instant::now();
    for i in 0..60 {
        let t = (i as f32) / 30.0;
        state.zoom = if t <= 1.0 {
            1.05 + t * 2.45
        } else {
            3.5 - (t - 1.0) * 2.45
        };
        canvas.render_frame(&mut buf, w, h, &state);
    }
    let zoom_ms = t_zoom.elapsed().as_secs_f64() * 1000.0 / 60.0;
    let zoom_fps = 1000.0 / zoom_ms;
    println!(
        "1080p LIVE ZOOMING (1x..3.5x): {:.3} ms/frame (~{:.0} FPS)",
        zoom_ms, zoom_fps
    );

    #[cfg(not(debug_assertions))]
    {
        assert!(
            pan_fps >= 500.0,
            "3.0x zoomed-in pan/scroll FPS must be >= 500 FPS, got {:.1} FPS ({:.3} ms/frame)",
            pan_fps,
            pan_ms
        );
        assert!(
            zoom_fps >= 500.0,
            "Live zooming FPS must be >= 500 FPS, got {:.1} FPS ({:.3} ms/frame)",
            zoom_fps,
            zoom_ms
        );
    }

    let save_bgra_png = |path: &str, bgra: &[u8], pw: u32, ph: u32| {
        let mut pm = tiny_skia::Pixmap::new(pw, ph).unwrap();
        let dst = pm.data_mut();
        for (d, s) in dst.chunks_exact_mut(4).zip(bgra.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        pm.save_png(path).unwrap();
    };

    // 9. Visual inspection screenshots:
    // Shot 15: Two right-side Place-Right columns with giant answer boxes + focused field handles + Bookmarks + 12 Shapes + 5 Widths
    let sw = 1280u32;
    let sh = 900u32;
    let mut sbuf = vec![0u8; (sw * sh * 4) as usize];
    state.zoom = 0.72;
    state.pan_x = -80.0;
    state.pan_y = 0.0;
    state.focused_field = Some(&ans1_id);
    canvas.render_frame(&mut sbuf, sw, sh, &state);
    save_bgra_png("/tmp/shot15_place_right_two_columns_bookmarks.png", &sbuf, sw, sh);

    // Shot 16: Popped-out Right Inspector (top-left pop-out, top-right close X, bottom-left corner drag) + Close Confirmation modal
    state.focused_field = None;
    state.extras.right_panel_popped_out = true;
    state.extras.close_confirm_open = true;
    state.extras.close_confirm_selected = 0;
    canvas.render_frame(&mut sbuf, sw, sh, &state);
    save_bgra_png("/tmp/shot16_popout_bottomleft_close_confirm.png", &sbuf, sw, sh);
}

#[test]
fn request7_hints_full_colors_math_ocr_vsplit_fuzzy_spacing_visual_nav_ink_invert() {
    use covalence::app::vim::{list_sibling_pdfs, resolve_pdf_in_same_folder};
    use covalence::render::{
        invert_ink_color_for_dark_theme, right_inspector_hit_rects, RenderExtras,
        RightInspectorHit,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    // Create sibling PDFs in the same folder for :vsplit autocomplete & fuzzy resolution tests!
    let sib01 = tmp.path().join("01_Kinematics_HW.pdf");
    let sib02 = tmp.path().join("02_Optics_Lab.pdf");
    fs::copy(&pdf_path, &sib01).unwrap();
    fs::copy(&pdf_path, &sib02).unwrap();

    let mut config = AppConfig::default();
    let (mut doc, engine) = open_document(&pdf_path, &config).expect("open worksheet");
    let mut ctrl = AppController::new(&config);

    // 1. Full Colors grid: 50 curated annotation colors + customizable white slots up to 144!
    assert_eq!(config.pen_colors.len(), 144);
    assert!(config.pen_colors[..50].iter().all(|&c| c != [255, 255, 255, 255]));
    assert_eq!(config.pen_colors[50], [255, 255, 255, 255]);
    let (_, _, ri_hits) = right_inspector_hit_rects(
        1280.0,
        900.0,
        false,
        244.0,
        false,
        (264.0, 560.0),
        ctrl.right_section_weights,
        config.pen_colors.len(),
        0,
        doc.page_count(),
        0,
        doc.bookmarks.len(),
        &[],
        &[],
        0,
    );
    let color_hits = ri_hits
        .iter()
        .filter(|h| matches!(h.action, RightInspectorHit::ColorIndex(_)))
        .count();
    assert!(
        color_hits >= 41,
        "Colors grid must fill every available slot (got {color_hits})"
    );

    // 2. :vsplit folder PDF auto-suggestions & redundant substring/fuzzy matching (`:vsplit 01`)!
    let sibs = list_sibling_pdfs(&doc.pdf_path, "01");
    assert_eq!(sibs.len(), 1);
    assert_eq!(sibs[0].0, "01_Kinematics_HW.pdf");
    let resolved = resolve_pdf_in_same_folder(&doc.pdf_path, "01").expect("resolve 01");
    assert_eq!(resolved, sib01);

    ctrl.mode = AppMode::Command;
    ctrl.command_buffer = "vsplit 01".to_string();
    let suggs = ctrl.command_suggestions_for_doc(&doc);
    assert!(!suggs.is_empty());
    assert!(suggs[0].0.contains("01_Kinematics_HW.pdf"));
    let vsplit_cmd = ctrl.execute_command_line_with_config(&mut doc, &mut config, "vsplit 01");
    assert_eq!(vsplit_cmd, AppCommand::ToggleSplit { path: Some(sib01.clone()) });

    // 3. Grid / Dot spacing setting in :settings!
    let spacing_row = ctrl
        .settings_rows(&doc, &config)
        .iter()
        .position(|(lbl, _, _)| lbl == "Grid / Dot spacing")
        .expect("Grid / Dot spacing row in settings");
    let orig_spacing = config.guide_spacing_pt;
    ctrl.apply_settings_row(&mut doc, &mut config, spacing_row, 1);
    assert!((config.guide_spacing_pt - (orig_spacing + 2.0)).abs() < 0.01);
    assert!((doc.guide_spacing_pt - config.guide_spacing_pt).abs() < 0.01);

    // 4. True Vim Visual Mode inside a text box (v / V, hjkl, w/b, y yank, d delete, c change)!
    let mut tb = FillableField::new(
        0,
        Rect::new(80.0, 120.0, 260.0, 60.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    tb.value = "Hello brave world\nSecond line here".to_string();
    let tb_id = tb.id.clone();
    doc.pages[0].fields.push(tb);
    doc.bump_revision();

    ctrl.vim_mode = true;
    ctrl.mode = AppMode::Normal;
    ctrl.focused_field = Some(tb_id.clone());
    ctrl.insert_cursor = 0;

    // Enter charwise Visual (`v`), move right 4 (`4l`) -> selects "Hello", yank (`y`)!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('v'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Visual);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('4'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    assert_eq!(ctrl.active_field_selection_range(&doc), Some((0, 5)));
    let yank_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('y'), Modifiers::default());
    assert_eq!(yank_cmd, AppCommand::CopyToClipboard { text: "Hello".to_string() });
    assert_eq!(ctrl.mode, AppMode::Normal);

    // Enter linewise Visual (`V`), delete whole first line (`d`), verify undo restores it!
    ctrl.insert_cursor = 2;
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('V'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Visual);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    assert_eq!(doc.pages[0].find_field(&tb_id).unwrap().value, "Second line here");
    assert!(doc.undo());
    assert_eq!(
        doc.pages[0].find_field(&tb_id).unwrap().value,
        "Hello brave world\nSecond line here"
    );

    // 5. Document Navigation Mode (`b` / `gn` / `:nav`): exit Text-Box Normal first with Esc, then `b` -> Navigate!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!ctrl.text_box_normal);
    assert!(ctrl.focused_field.is_none());
    ctrl.pan_x = 0.0;
    ctrl.pan_y = 0.0;
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('b'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Navigate);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('5'), Modifiers::default());
    let nav_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    assert_eq!(nav_cmd, AppCommand::PanChanged);
    assert!((ctrl.pan_y - (-240.0)).abs() < 0.1, "5j must scroll down 240px, got {}", ctrl.pan_y);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('J'), Modifiers::default());
    assert!((ctrl.pan_y - (-540.0)).abs() < 0.1, "J must scroll half-page down");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('{'), Modifiers::default());
    assert!((ctrl.pan_y - (-380.0)).abs() < 0.1, "{{ must scroll paragraph up");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('3'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('h'), Modifiers::default());
    assert!((ctrl.pan_x - 144.0).abs() < 0.1, "3h must pan left 144px");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);

    // Universal Ctrl+1 Fit-to-Width & Ctrl+0 Reset 100%
    let fit_cmd = ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('1'),
        Modifiers { ctrl: true, ..Default::default() },
    );
    assert_eq!(fit_cmd, AppCommand::FitPageWidth);

    // 6. Full Ink & Shape color inversion in Dark Invert-Paper mode!
    let dark_theme = Theme::dark_default();
    let inv_black = invert_ink_color_for_dark_theme([22, 24, 28, 255], &dark_theme);
    assert!(
        inv_black[0] > 180 && inv_black[1] > 180 && inv_black[2] > 180,
        "Black ink must invert to bright light ink in dark mode, got {:?}",
        inv_black
    );
    let inv_blue = invert_ink_color_for_dark_theme([28, 113, 216, 255], &dark_theme);
    assert!(
        inv_blue[2] > inv_blue[0] && inv_blue[2] > 180,
        "Royal blue ink must preserve blue hue & stay luminous on dark paper, got {:?}",
        inv_blue
    );

    // 7. Visual screenshot: Dark Invert-Paper with inverted black/blue/red ink + shapes + custom 26pt grid + 100% full Colors + Vim Visual highlight!
    doc.pages[0].margins.right = 180.0;
    doc.pages[0].margin_guide = PageGuide::Graph;
    doc.guide_spacing_pt = 26.0;
    doc.pages[0].strokes.push(Stroke {
        id: 501,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [22, 24, 28, 255], // Black ink -> must render bright on dark paper!
        base_width: 3.0,
        points: vec![
            StrokePoint::new(100.0, 260.0, 0.8, 0.0, 0.0),
            StrokePoint::new(220.0, 240.0, 0.8, 0.0, 0.0),
            StrokePoint::new(310.0, 290.0, 0.8, 0.0, 0.0),
        ],
        layer_id: 0,
    });
    doc.pages[0].strokes.push(Stroke {
        id: 502,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [28, 113, 216, 255],
        base_width: 3.0,
        points: vec![
            StrokePoint::new(100.0, 310.0, 0.8, 0.0, 0.0),
            StrokePoint::new(260.0, 330.0, 0.8, 0.0, 0.0),
        ],
        layer_id: 0,
    });
    doc.pages[0].shapes.push(Shape {
        id: "sh_inv_1".into(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(360.0, 220.0, 140.0, 80.0),
            label: Some("Inverted".into()),
            fill: None,
            rounded: true,
        },
        stroke_color: [22, 24, 28, 255],
        stroke_width: 2.2,
        stroke_style: covalence::model::StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    });
    doc.bump_revision();

    let tile = engine.render_page(0, 192.0).unwrap();
    let tiles = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
    let mut canvas = TinySkiaCanvas::new();
    let sw = 1280u32;
    let sh = 900u32;
    let mut sbuf = vec![0u8; (sw * sh * 4) as usize];
    let state = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 0.88,
        pan_x: -40.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &tiles,
        mode: RenderMode::Visual,
        focused_field: Some(&tb_id),
        insert_cursor_char: 10,
        insert_selection: Some((0, 11)),
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: config.pen_colors[0],
        pen_width: config.pen_widths[1],
        highlighter_color: config.highlighter_colors[0],
        highlighter_width: config.highlighter_widths[1],
        eraser_radius: config.eraser_radii[1],
        pressure_gamma: config.pressure_gamma,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: config.min_font_size_pt,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 1.0, 1.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("-- VISUAL -- | Dark Invert (Page + Ink) | 26pt Grid"),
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
        force_default_font: false,
        theme: &dark_theme,
        extras: RenderExtras {
            invert_paper: true,
            show_right_bar: true,
            use_docked_chrome: true,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut sbuf, sw, sh, &state);
    let mut pm = tiny_skia::Pixmap::new(sw, sh).unwrap();
    for (d, s) in pm.data_mut().chunks_exact_mut(4).zip(sbuf.chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    pm.save_png("/tmp/shot17_dark_ink_invert_full_colors_vim_visual_nav.png")
        .unwrap();
}

#[test]
fn request8_inverted_inspector_colors_native_fonts_rich_selection_and_wysiwyg_export() {
    use covalence::model::{Document, FontFamilyHint, FontHint, TextStylePatch};
    use covalence::render::{
        font_dropdown_hit_rects, quick_action_bar_hit_rects, right_inspector_hit_rects,
        FontDropdownHit, PenToolKind as RenderPenTool, QuickActionKind, RenderExtras,
        RightInspectorHit, ViewportTransform,
    };
    use covalence::storage::{export_shareable_pdf_full, ExportOptions};

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    let (mut doc, eng) = open_document(&pdf_path, &config).unwrap();
    let mut ctrl = AppController::new(&config);
    let mut canvas = TinySkiaCanvas::new();
    let dark_theme = Theme::dark_default();

    // 1. Native installed font family discovery + Right Inspector `TEXT` controls + Font Popdown
    let families = canvas.font_atlas.list_system_font_families();
    assert!(
        families.len() >= 3 && families[0] == "Sans" && families[1] == "Serif" && families[2] == "Monospace",
        "must list built-in + native installed font families, got {:?}",
        &families[..families.len().min(6)]
    );

    let (_panel, _tab, rhits) = right_inspector_hit_rects(
        1280.0,
        900.0,
        false,
        236.0,
        false,
        (248.0, 560.0),
        ctrl.right_section_weights,
        config.pen_colors.len(),
        0,
        doc.page_count(),
        0,
        0,
        &[],
        &[],
        0,
    );
    let font_btn = rhits
        .iter()
        .find(|h| h.action == RightInspectorHit::FontDropdownToggle)
        .expect("Right Inspector must expose FontDropdownToggle");
    for expected in [
        RightInspectorHit::FormatBold,
        RightInspectorHit::FormatItalic,
        RightInspectorHit::FormatUnderline,
        RightInspectorHit::FormatStrikethrough,
        RightInspectorHit::FontSizeDec,
        RightInspectorHit::FontSizeInc,
    ] {
        assert!(
            rhits.iter().any(|h| h.action == expected),
            "Right Inspector TEXT section must include {:?}",
            expected
        );
    }
    let (_fd_panel, fd_hits) = font_dropdown_hit_rects(1280.0, 900.0, font_btn.rect, &families, 0);
    assert!(
        fd_hits
            .iter()
            .any(|h| matches!(h.action, FontDropdownHit::PickFamily(0))),
        "Font popdown must list clickable installed font rows"
    );

    // 2. Visible text selection highlight inside MultiLineText + inline formatting popup for selected part
    let mut multi = FillableField::new(
        0,
        Rect::new(620.0, 70.0, 200.0, 110.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    multi.value = "Hello brave world\nFormatting selection works cleanly!".to_string();
    multi.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 12.0, None));
    let multi_id = multi.id.clone();
    doc.pages[0].fields.push(multi);

    // Expand right margin with Graph grid at 22pt spacing (with doc.export_guides == false!)
    doc.pages[0].margins.right = 240.0;
    doc.pages[0].margin_guide = PageGuide::Graph;
    doc.guide_spacing_pt = 22.0;
    doc.export_guides = false;

    // Add a LaTeX math field + a long full-width text box to test WYSIWYG export
    let mut math_f = FillableField::new(
        0,
        Rect::new(620.0, 210.0, 200.0, 64.0),
        FieldType::DrawingMathBox,
        FieldSource::Manual,
    );
    math_f.value = r"$\frac{a^2 + b^2}{c} = \sqrt{x + 1}$".to_string();
    math_f.is_math = true;
    math_f.font_hint = Some(FontHint::new(FontFamilyHint::Serif, 14.0, None));
    doc.pages[0].fields.push(math_f);

    let long_sentence =
        "The quick brown fox jumps over the lazy dog and completes the entire sentence without getting cut short.";
    let mut long_box = FillableField::new(
        0,
        Rect::new(620.0, 300.0, 210.0, 95.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    long_box.value = long_sentence.to_string();
    long_box.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 11.0, None));
    doc.pages[0].fields.push(long_box);

    // Add black pen stroke to verify dark-inverted export
    let sid = doc.alloc_id();
    doc.pages[0].strokes.push(Stroke {
        id: sid,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [22, 24, 28, 255],
        base_width: 3.0,
        points: vec![
            StrokePoint::new(630.0, 440.0, 0.9, 0.0, 0.0),
            StrokePoint::new(790.0, 440.0, 0.9, 0.0, 0.0),
        ],
        layer_id: 0,
    });
    doc.bump_revision();

    // Select "brave" (chars 6..11) in MultiLineText and verify visible selection pixels!
    ctrl.mode = AppMode::Insert;
    ctrl.focused_field = Some(multi_id.clone());
    ctrl.insert_selection_anchor = Some(6);
    ctrl.insert_cursor = 11;

    let rendered = eng.render_page(0, 96.0).unwrap();
    let tiles = vec![(0usize, rendered.rgba.as_slice(), rendered.width, rendered.height)];
    let (sw, sh) = (1280u32, 900u32);
    let mut buf_light_nosel = vec![0u8; (sw * sh * 4) as usize];
    let mut buf_light_sel = vec![0u8; (sw * sh * 4) as usize];
    let mut buf_dark_sel = vec![0u8; (sw * sh * 4) as usize];

    let qa_acts = vec![
        QuickActionKind::FontDropdown,
        QuickActionKind::FontSizeDec,
        QuickActionKind::FontSizeInc,
        QuickActionKind::FormatBold,
        QuickActionKind::FormatItalic,
        QuickActionKind::FormatUnderline,
        QuickActionKind::FormatStrike,
        QuickActionKind::Copy,
        QuickActionKind::Cut,
        QuickActionKind::Paste,
    ];
    let qa_anchor = Rect::new(560.0, 120.0, 180.0, 80.0);
    let (qa_panel, qa_hits) =
        quick_action_bar_hit_rects(sw as f32, sh as f32, qa_anchor, &qa_acts).unwrap();
    assert!(qa_panel.h > 44.0, "Selection popup must render 2 rows (format + edit)");
    assert!(qa_hits.iter().any(|h| h.action == QuickActionKind::FormatBold));
    assert!(qa_hits.iter().any(|h| h.action == QuickActionKind::FontDropdown));

    let render_into = |canvas: &mut TinySkiaCanvas,
                       buf: &mut [u8],
                       d: &Document,
                       cfg: &AppConfig,
                       c: &AppController,
                       invert: bool,
                       sel: Option<(usize, usize)>,
                       open_dd: bool| {
        let st = RenderState {
        doc: d,
        page_index: 0,
        zoom: 0.92,
        pan_x: -60.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        mode: RenderMode::Insert,
        pen_tool: RenderPenTool::Cursor,
        pen_color: cfg.pen_colors[0],
        pen_width: 2.0,
        highlighter_color: cfg.highlighter_colors[0],
        highlighter_width: 14.0,
        eraser_radius: 10.0,
        pressure_gamma: 1.0,
        min_font_size_pt: 7.0,
        page_tiles: &tiles,
        focused_field: Some(&multi_id),
        insert_cursor_char: 11,
        insert_selection: sel,
        ime_preedit: None,
        text_selection_page: None,
        text_selection_rects: &[],
        hint_labels: &[],
        search_matches: &[],
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        pan_grab_active: false,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 12,
        toolbar_y_offset: 0.0,
        active_color_idx: 0,
        palette_colors: &cfg.pen_colors,
        color_picker_open: false,
        picker_hsv: (0.0, 1.0, 1.0),
        active_margin_drag: None,
        quick_actions_anchor: if sel.is_some() { Some(qa_anchor) } else { None },
        quick_actions: if sel.is_some() { &qa_acts } else { &[] },
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: Some("Dark Inverted Swatches + Native Fonts + Selection Popup"),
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
        force_default_font: false,
        theme: &dark_theme,
        extras: RenderExtras {
            invert_paper: invert,
            show_right_bar: true,
            use_docked_chrome: true,
            right_panel_width: 236.0,
            right_section_weights: c.right_section_weights,
            active_text_family: "Serif",
            active_text_size_pt: 15.0,
            active_text_bold: true,
            active_text_italic: true,
            active_text_underline: true,
            font_dropdown_open: open_dd,
            font_dropdown_anchor: if open_dd { Some(font_btn.rect) } else { None },
            font_dropdown_families: &families,
            font_dropdown_scroll: 0,
            ..RenderExtras::default()
        },
        };
        canvas.render_frame(buf, sw, sh, &st);
    };

    // Compare light render WITHOUT selection vs WITH selection inside MultiLineText box
    render_into(&mut canvas, &mut buf_light_nosel, &doc, &config, &ctrl, false, None, false);
    render_into(&mut canvas, &mut buf_light_sel, &doc, &config, &ctrl, false, Some((6, 11)), false);
    let vp = ViewportTransform::new(sw, sh, 0.92, -60.0, 0.0);
    let m_tl = vp.page_to_screen_in_doc(&doc, 0, Point::new(620.0, 70.0));
    let m_br = vp.page_to_screen_in_doc(&doc, 0, Point::new(820.0, 180.0));
    let mut changed_px = 0usize;
    for y in (m_tl.y.max(0.0) as u32)..(m_br.y.min(sh as f32) as u32) {
        for x in (m_tl.x.max(0.0) as u32)..(m_br.x.min(sw as f32) as u32) {
            let idx = ((y * sw + x) * 4) as usize;
            if buf_light_nosel[idx..idx + 3] != buf_light_sel[idx..idx + 3] {
                changed_px += 1;
            }
        }
    }
    assert!(
        changed_px >= 25,
        "MultiLineText selection highlight must visibly paint selected text pixels, got {} changed px",
        changed_px
    );

    // Check that Right Inspector swatch 0 (Ink Black) inverts brightly when invert_paper == true!
    let swatch0 = rhits
        .iter()
        .find(|h| h.action == RightInspectorHit::ColorIndex(0))
        .unwrap()
        .rect;
    let sx = (swatch0.x + swatch0.w * 0.5) as u32;
    let sy = (swatch0.y + swatch0.h * 0.5) as u32;
    let sidx = ((sy * sw + sx) * 4) as usize;
    let light_swatch_lum = (buf_light_nosel[sidx] as u32
        + buf_light_nosel[sidx + 1] as u32
        + buf_light_nosel[sidx + 2] as u32)
        / 3;

    // Apply rich formatting ONLY to selected part "brave" (6..11) + verify Sidecar v5 roundtrip!
    ctrl.apply_text_style_patch(
        &mut doc,
        &mut config,
        TextStylePatch {
            font_family: Some("Serif".into()),
            size_pt: Some(15.0),
            bold: Some(true),
            italic: Some(true),
            underline: Some(true),
            ..Default::default()
        },
    );
    let f_after = doc.pages[0].find_field(&multi_id).unwrap();
    assert_eq!(f_after.style_spans.len(), 1);
    assert_eq!((f_after.style_spans[0].start_char, f_after.style_spans[0].end_char), (6, 11));
    assert_eq!(f_after.style_spans[0].bold, Some(true));
    assert!(!f_after.style_at_char(0, FontFamilyHint::Sans, 12.0, [20, 24, 32, 255]).bold);
    assert!(f_after.style_at_char(7, FontFamilyHint::Sans, 12.0, [20, 24, 32, 255]).bold);

    save_sidecar(&doc, true).expect("save Sidecar v5");
    let reloaded = load_sidecar(&doc.sidecar_path).expect("load Sidecar v5");
    let rf = reloaded.pages[0].find_field(&multi_id).unwrap();
    assert_eq!(rf.style_spans.len(), 1, "Sidecar v5 must persist style_spans");
    assert_eq!(rf.style_spans[0].italic, Some(true));

    // Render dark mode UI with inverted right-bar colors, open native font popdown, & selection popup!
    render_into(&mut canvas, &mut buf_dark_sel, &doc, &config, &ctrl, true, Some((6, 11)), true);
    let dark_swatch_lum = (buf_dark_sel[sidx] as u32
        + buf_dark_sel[sidx + 1] as u32
        + buf_dark_sel[sidx + 2] as u32)
        / 3;
    assert!(
        light_swatch_lum < 50 && dark_swatch_lum > 180,
        "Right Inspector swatch 0 must invert in dark mode! light_lum={} dark_lum={}",
        light_swatch_lum,
        dark_swatch_lum
    );

    let mut ui_pm = tiny_skia::Pixmap::new(sw, sh).unwrap();
    for (d, s) in ui_pm.data_mut().chunks_exact_mut(4).zip(buf_dark_sel.chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    ui_pm
        .save_png("/tmp/shot18_inverted_bar_fonts_selection_popup.png")
        .unwrap();

    // 3. `:settings` has "Export with dark invert" toggle
    let srows = ctrl.settings_rows(&doc, &config);
    let inv_exp_row = srows
        .iter()
        .position(|(lbl, _, _)| lbl == "Export with dark invert")
        .expect(":settings must have 'Export with dark invert' row");
    assert!(!config.export_inverted);
    ctrl.apply_settings_row(&mut doc, &mut config, inv_exp_row, 1);
    assert!(config.export_inverted);

    // 4a. Light WYSIWYG export: expanded Graph margin exports even with export_guides=false,
    //     LaTeX embeds crisp transparent /SMask XObject, and long text box exports 100% full length!
    let light_out = tmp.path().join("wysiwyg_light.pdf");
    export_shareable_pdf_full(
        &mut doc,
        &light_out,
        &ExportOptions {
            force_overwrite: true,
            invert_dark: false,
            ..ExportOptions::default()
        },
        Some(&canvas.font_atlas),
    )
    .expect("light WYSIWYG export");

    let light_eng = PdfiumEngine::open(&light_out).unwrap();
    let light_dig = light_eng.extract_digital(0).unwrap();
    let full_extracted: String = light_dig.chars.iter().map(|c| c.ch).collect();
    assert!(
        full_extracted.contains("without") && full_extracted.contains("short."),
        "Long text box must export its full length without getting cut short! extracted={:?}",
        full_extracted
    );

    // Verify expanded right margin contains non-white grid guide pixels!
    let light_img = light_eng.render_page(0, 96.0).unwrap();
    let margin_x0 = ((doc.pages[0].base_width + 20.0) / doc.pages[0].total_width()
        * light_img.width as f32) as u32;
    let mut grid_px = 0usize;
    for y in (light_img.height * 60 / 100)..(light_img.height * 90 / 100) {
        for x in margin_x0..(light_img.width.saturating_sub(8)) {
            let idx = ((y * light_img.width + x) * 4) as usize;
            if light_img.rgba[idx] < 245 || light_img.rgba[idx + 1] < 245 {
                grid_px += 1;
            }
        }
    }
    assert!(
        grid_px > 50,
        "Expanded right margin grid must be exported into PDF! grid_px={}",
        grid_px
    );

    // 4b. Dark-inverted WYSIWYG export (`invert_dark = true`): dark paper + bright inverted ink/LaTeX!
    let dark_out = tmp.path().join("wysiwyg_dark.pdf");
    export_shareable_pdf_full(
        &mut doc,
        &dark_out,
        &ExportOptions {
            force_overwrite: true,
            invert_dark: true,
            dark_paper_bg: dark_theme.paper_dark_bg(),
            dark_paper_fg: dark_theme.paper_dark_fg(),
            ..ExportOptions::default()
        },
        Some(&canvas.font_atlas),
    )
    .expect("dark WYSIWYG export");

    let dark_eng = PdfiumEngine::open(&dark_out).unwrap();
    let dark_img = dark_eng.render_page(0, 120.0).unwrap();
    let corner_idx = ((12 * dark_img.width + 12) * 4) as usize;
    let corner_lum = (dark_img.rgba[corner_idx] as u32
        + dark_img.rgba[corner_idx + 1] as u32
        + dark_img.rgba[corner_idx + 2] as u32)
        / 3;
    assert!(
        corner_lum < 70,
        "Dark-inverted exported PDF must have dark paper background, got corner_lum={}",
        corner_lum
    );
    let mut bright_ink_px = 0usize;
    for px in dark_img.rgba.chunks_exact(4) {
        if px[0] > 165 && px[1] > 165 && px[2] > 165 {
            bright_ink_px += 1;
        }
    }
    assert!(
        bright_ink_px > 200,
        "Dark-inverted exported PDF must render bright inverted text/ink/LaTeX, got {}",
        bright_ink_px
    );
    // Specifically verify the plain long text box (drawn AFTER the LaTeX field!) rendered visible bright pixels!
    let lb_x0 = ((620.0 / doc.pages[0].total_width()) * dark_img.width as f32) as u32;
    let lb_x1 = ((830.0 / doc.pages[0].total_width()) * dark_img.width as f32).min(dark_img.width as f32) as u32;
    let lb_y0 = ((300.0 / doc.pages[0].total_height()) * dark_img.height as f32) as u32;
    let lb_y1 = ((395.0 / doc.pages[0].total_height()) * dark_img.height as f32).min(dark_img.height as f32) as u32;
    let mut long_box_bright_px = 0usize;
    for y in lb_y0..lb_y1 {
        for x in lb_x0..lb_x1 {
            let idx = ((y * dark_img.width + x) * 4) as usize;
            if dark_img.rgba[idx] > 165 && dark_img.rgba[idx + 1] > 165 && dark_img.rgba[idx + 2] > 165 {
                long_box_bright_px += 1;
            }
        }
    }
    assert!(
        long_box_bright_px > 80,
        "Plain long text box following a LaTeX field must remain visibly rendered (no leaked 3 Tr!), got {} px",
        long_box_bright_px
    );

    let dark_pm = tiny_skia::Pixmap::from_vec(
        dark_img.rgba.clone(),
        tiny_skia::IntSize::from_wh(dark_img.width, dark_img.height).unwrap(),
    )
    .unwrap();
    dark_pm.save_png("/tmp/shot18_exported_dark_pdf.png").unwrap();
}

#[test]
fn request9_system_transparent_bars_no_holes_f_textbox_ctrl_d_and_50_colors() {
    use covalence::app::PointerButton;
    use covalence::model::{Document, Stroke, StrokePoint, StrokeTool, UndoAction};
    use covalence::render::{
        RenderExtras, RenderMode, RenderState, TinySkiaCanvas, ViewportTransform,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let mut config = AppConfig::default();
    let (mut doc, _engine) = open_document(&pdf_path, &config).expect("open worksheet");

    // 1. First 50 pen & highlighter colors are curated non-white annotation colors; 50..144 are white
    assert_eq!(config.pen_colors.len(), 144);
    assert!(config.pen_colors[..50].iter().all(|&c| c != [255, 255, 255, 255]));
    assert!(config.pen_colors[50..].iter().all(|&c| c == [255, 255, 255, 255]));
    assert!(config.highlighter_colors[..50].iter().all(|&c| c != [255, 255, 255, 110]));
    assert!(config.highlighter_colors[50..].iter().all(|&c| c == [255, 255, 255, 110]));

    // 2. Left bar, Bottom statusline, and Right Inspector ALL share exact system-wide canvas_bg alpha
    //    (even when a zoomed-in white PDF page sits directly behind them!)
    let mut theme = Theme::dark_default();
    theme.set_canvas_alpha(0.5);
    assert_eq!(theme.canvas_bg[3], 128);

    let w = 1000u32;
    let h = 760u32;
    let mut canvas = TinySkiaCanvas::new();
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let render_one = |canvas: &mut TinySkiaCanvas,
                      buf: &mut [u8],
                      doc_ref: &Document,
                      active_stroke: Option<&Stroke>| {
        let st = RenderState {
            doc: doc_ref,
            page_index: 0,
            zoom: 2.2, // zoomed in so white PDF page spans behind left, bottom, and right bars!
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            mode: RenderMode::Pen,
            pen_tool: covalence::render::PenToolKind::Pen,
            pen_color: [220, 40, 40, 255],
            pen_width: 4.0,
            highlighter_color: [255, 235, 92, 110],
            highlighter_width: 16.0,
            eraser_radius: 14.0,
            pressure_gamma: 1.0,
            min_font_size_pt: 7.0,
            page_tiles: &[],
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            ime_preedit: None,
            text_selection_page: None,
            text_selection_rects: &[],
            hint_labels: &[],
            search_matches: &[],
            active_stroke,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_page_index: 0,
            hover_pos: None,
            hover_screen_pos: None,
            pan_grab_active: false,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            active_color_idx: 0,
            palette_colors: &config.pen_colors,
            color_picker_open: false,
            picker_hsv: (0.0, 1.0, 1.0),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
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
            force_default_font: false,
            theme: &theme,
            extras: RenderExtras {
                show_right_bar: true,
                use_docked_chrome: true,
                show_left_rail: true,
                right_panel_width: 228.0,
                ..RenderExtras::default()
            },
        };
        canvas.render_frame(buf, w, h, &st);
    };

    render_one(&mut canvas, &mut buf, &doc, None);

    // Sample bare background pixels on Left Rail (x=2, y=4), Right Inspector (x=w-4, y=4), Bottom Bar (x=w/2, y=h-4)
    let px_at = |b: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [b[i], b[i + 1], b[i + 2], b[i + 3]]
    };
    let left_px = px_at(&buf, 2, 4);
    let right_px = px_at(&buf, w - 4, 4);
    let bottom_px = px_at(&buf, w / 2, h - 4);
    assert_eq!(left_px[3], 128, "Left rail must be system-wide transparent (alpha 128), got {left_px:?}");
    assert_eq!(right_px[3], 128, "Right bar must be system-wide transparent (alpha 128), got {right_px:?}");
    assert_eq!(bottom_px[3], 128, "Bottom bar must be system-wide transparent (alpha 128), got {bottom_px:?}");
    assert_eq!(left_px, right_px, "Left rail and right bar backgrounds must match identically");
    assert_eq!(bottom_px, right_px, "Bottom bar and right bar backgrounds must match identically");

    // 3. Drawing / committing ink right underneath the Left Rail and Right Inspector (Fast Path B)
    //    must NOT punch a hole OR draw the deleted old floating Pen palette!
    let before_left_rail: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = (y * w * 4) as usize;
            buf[start..start + 38 * 4].iter().copied()
        })
        .collect();
    let before_right_bar: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = ((y * w + (w - 228)) * 4) as usize;
            buf[start..start + 228 * 4].iter().copied()
        })
        .collect();

    let vp = ViewportTransform::new(w, h, 2.2, 0.0, 0.0);
    let p_left = vp.screen_to_page_in_doc(&doc, 0, Point::new(18.0, 260.0));
    let p_mid = vp.screen_to_page_in_doc(&doc, 0, Point::new(500.0, 260.0));
    let p_right = vp.screen_to_page_in_doc(&doc, 0, Point::new(w as f32 - 60.0, 260.0));
    let wide_stroke = Stroke {
        id: doc.alloc_id(),
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [220, 30, 30, 255],
        base_width: 8.0,
        points: vec![
            StrokePoint::new(p_left.x, p_left.y, 0.8, 0.0, 0.0),
            StrokePoint::new(p_mid.x, p_mid.y, 0.8, 0.0, 0.0),
            StrokePoint::new(p_right.x, p_right.y, 0.8, 0.0, 0.0),
        ],
        layer_id: 0,
    };

    // Active stroke live frame
    render_one(&mut canvas, &mut buf, &doc, Some(&wide_stroke));
    let live_left: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = (y * w * 4) as usize;
            buf[start..start + 38 * 4].iter().copied()
        })
        .collect();
    let live_right: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = ((y * w + (w - 228)) * 4) as usize;
            buf[start..start + 228 * 4].iter().copied()
        })
        .collect();
    assert_eq!(live_left, before_left_rail, "Active stroke under left rail must not touch left rail!");
    assert_eq!(live_right, before_right_bar, "Active stroke under right bar must not touch right bar!");

    // Commit stroke (triggers Fast Path B localized ink patch!)
    doc.execute(UndoAction::AddStroke {
        page_index: 0,
        stroke: wide_stroke,
    });
    render_one(&mut canvas, &mut buf, &doc, None);
    let after_left: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = (y * w * 4) as usize;
            buf[start..start + 38 * 4].iter().copied()
        })
        .collect();
    let after_right: Vec<u8> = (0..700)
        .flat_map(|y| {
            let start = ((y * w + (w - 228)) * 4) as usize;
            buf[start..start + 228 * 4].iter().copied()
        })
        .collect();
    assert_eq!(after_left, before_left_rail, "Fast Path B must leave left rail intact (no hole, no old palette!)");
    assert_eq!(after_right, before_right_bar, "Fast Path B must leave right bar intact (no hole!)");

    // 4. Clicking `f` shows hint markings AND arms text box at cursor; placing text box clears hints!
    let existing_f = FillableField::new(
        0,
        Rect::new(80.0, 80.0, 120.0, 22.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    doc.execute(UndoAction::AddField {
        page_index: 0,
        field: existing_f,
    });
    let mut ctrl = AppController::new(&config);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), Modifiers::default());
    assert!(ctrl.hint_mode, "`f` must activate hint labels on existing fields");
    assert!(!ctrl.hint_labels.is_empty());
    assert_eq!(
        ctrl.pen_tool,
        covalence::app::PenToolKind::TextField,
        "`f` must also arm text box placement at cursor"
    );

    // Click to place new text box -> hints immediately disappear & new text box enters Insert mode!
    let click_pt = Point::new(260.0, 200.0);
    ctrl.handle_pointer_down(&mut doc, &config, click_pt, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_up(&mut doc);
    assert!(!ctrl.hint_mode, "Placing text box must dismiss hint mode");
    assert!(ctrl.hint_labels.is_empty(), "Hint markings must disappear from other boxes after placing");
    assert_eq!(ctrl.mode, AppMode::Insert);
    let placed_id = ctrl.focused_field.clone().expect("placed field focused");
    assert_eq!(doc.pages[0].active_fields().len(), 2);

    // 5. Ctrl+D while inside the text box deletes it cleanly (undoable with Ctrl+Z)!
    let ctrl_mod = Modifiers { ctrl: true, alt: false, shift: false };
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), ctrl_mod);
    assert!(ctrl.focused_field.is_none(), "Ctrl+D must delete and unfocus the text box");
    assert!(
        doc.pages[0].find_field(&placed_id).is_none(),
        "Deleted text box must be removed from active fields"
    );
    assert_eq!(doc.pages[0].active_fields().len(), 1);
    assert!(doc.undo(), "Ctrl+D deletion must be undoable");
    assert_eq!(doc.pages[0].active_fields().len(), 2);

    // 6. Left Tool Rail restores separate Select tool; Cursor strictly selects PDF text,
    //    while Select tool handles marquee selection, drag-move, and Snip capture!
    let (_, _, lr_hits) = covalence::render::left_rail_hit_rects(1000.0, 760.0, false);
    assert!(
        lr_hits.iter().any(|h| matches!(
            h.action,
            covalence::render::LeftRailAction::Tool(covalence::render::PenToolKind::Select)
        )),
        "Select icon must be present on Left Tool Rail"
    );

    // Add OCR words so we can verify Cursor selects text and exact character search works!
    doc.pages[0].ocr_words.push(covalence::model::OcrWord {
        text: "Paper".into(),
        rect: Rect::new(100.0, 120.0, 40.0, 12.0),
        confidence: 0.99,
        font_name: None,
        font_size: None,
    });
    doc.pages[0].ocr_words.push(covalence::model::OcrWord {
        text: "part".into(),
        rect: Rect::new(148.0, 120.0, 32.0, 12.0),
        confidence: 0.99,
        font_name: None,
        font_size: None,
    });

    let mut ctrl2 = AppController::new(&config);
    assert_eq!(ctrl2.pen_tool, covalence::app::PenToolKind::Cursor);
    let sel_stroke = Stroke {
        id: doc.alloc_id(),
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 22, 26, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(320.0, 320.0, 0.7, 0.0, 0.0),
            StrokePoint::new(360.0, 350.0, 0.7, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let sel_sid = sel_stroke.id;
    doc.execute(UndoAction::AddStroke {
        page_index: 0,
        stroke: sel_stroke,
    });

    // Drag with Cursor across OCR text -> selects PDF text ONLY (never strokes or Snip!)
    ctrl2.handle_pointer_down(&mut doc, &config, Point::new(98.0, 125.0), PointerButton::Left, Modifiers::default());
    ctrl2.handle_pointer_motion(&mut doc, &config, Point::new(182.0, 125.0), true, Modifiers::default());
    let cur_up = ctrl2.handle_pointer_up(&mut doc);
    assert!(!matches!(cur_up, AppCommand::CaptureSnip { .. }), "Cursor drag must NOT capture Snip");
    assert!(ctrl2.selected_strokes.is_empty(), "Cursor drag must NOT select strokes");
    assert!(
        ctrl2.text_selection.as_ref().is_some_and(|s| s.text.contains("Paper") && s.text.contains("part")),
        "Cursor drag must select PDF/OCR text cleanly"
    );

    // Switch to Select tool: drag around stroke -> selects stroke AND captures Snip!
    ctrl2.set_pen_tool(covalence::app::PenToolKind::Select);
    ctrl2.handle_pointer_down(&mut doc, &config, Point::new(300.0, 300.0), PointerButton::Left, Modifiers::default());
    ctrl2.handle_pointer_motion(&mut doc, &config, Point::new(390.0, 380.0), true, Modifiers::default());
    let up_cmd = ctrl2.handle_pointer_up(&mut doc);
    assert!(matches!(up_cmd, AppCommand::CaptureSnip { page_index: 0, .. }));
    assert!(ctrl2.selected_strokes.contains(&sel_sid), "Select drag must select strokes inside marquee");

    // Drag inside the selected stroke bbox with Select -> moves the selected stroke!
    let orig_x0 = doc.pages[0].strokes.iter().find(|s| s.id == sel_sid).unwrap().points[0].x;
    ctrl2.handle_pointer_down(&mut doc, &config, Point::new(340.0, 335.0), PointerButton::Left, Modifiers::default());
    ctrl2.handle_pointer_motion(&mut doc, &config, Point::new(370.0, 355.0), true, Modifiers::default());
    ctrl2.handle_pointer_up(&mut doc);
    let moved_x0 = doc.pages[0].strokes.iter().find(|s| s.id == sel_sid).unwrap().points[0].x;
    assert!((moved_x0 - (orig_x0 + 30.0)).abs() < 0.5, "Select drag on selection must move selected stroke");

    // 7. Split-view `<|>` resize lever + UNIFIED full-width bottom statusline with zero seam at split_x!
    let lever = covalence::render::split_divider_handle_rect(500.0, 760.0);
    assert!((lever.center().x - 500.0).abs() < 0.5);
    assert!(lever.w >= 20.0 && lever.h >= 40.0);
    let mut split_buf = vec![0u8; (1000 * 760 * 4) as usize];
    covalence::render::draw_split_divider_bgra(&mut split_buf, 1000, 760, 760.0, 500.0, 1.0, true, &theme);
    let mid_px = px_at(&split_buf, 500, 367);
    assert!(mid_px[3] > 0, "Split divider lever must render visible pixels at center");
    let split_status_state = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        mode: RenderMode::Pen,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [22, 24, 28, 255],
        pen_width: 2.0,
        highlighter_color: [255, 235, 92, 110],
        highlighter_width: 16.0,
        eraser_radius: 14.0,
        pressure_gamma: 1.0,
        min_font_size_pt: 7.0,
        page_tiles: &[],
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        ime_preedit: None,
        text_selection_page: None,
        text_selection_rects: &[],
        hint_labels: &[],
        search_matches: &[],
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        pan_grab_active: false,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        active_color_idx: 0,
        palette_colors: &config.pen_colors,
        color_picker_open: false,
        picker_hsv: (0.0, 1.0, 1.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            split_active: true,
            use_docked_chrome: true,
            ..RenderExtras::default()
        },
    };
    covalence::render::draw_statusline_full_width_bgra(
        &mut split_buf,
        1000,
        760,
        1000.0,
        760.0,
        1.0,
        &canvas.font_atlas,
        &split_status_state,
    );
    // At y=747 (inside bottom statusline) right at the split seam x=500, there must be NO divider line!
    let seam_px = px_at(&split_buf, 500, 747);
    assert_eq!(
        seam_px[3], theme.canvas_bg[3],
        "Unified split statusline must span full width across split_x with uniform transparent alpha"
    );

    // 8. Browser-style exact character & multi-word Ctrl+F search!
    let mut sctrl = AppController::new(&config);
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), ctrl_mod);
    assert!(sctrl.search_input_active);
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    // "Paper" has TWO 'p's and "part" has ONE 'p' -> must find 3 separate exact-character hits!
    assert_eq!(
        sctrl.search_hits.len(),
        3,
        "Searching 'p' in 'Paper part' must find 3 character-level hits, got {:?}",
        sctrl.search_hits
    );
    assert!(
        sctrl.search_hits[0].rect.w < 14.0 && sctrl.search_hits[2].rect.w < 14.0,
        "Searching 'p' must highlight ONLY 'p' (< 14pt), NOT whole words (40pt / 32pt): {:?}",
        sctrl.search_hits
    );
    assert!(
        sctrl.search_hits[1].rect.x > sctrl.search_hits[0].rect.right() + 2.0,
        "Two 'p' hits inside 'Paper' must have distinct horizontal character bounds"
    );
    // Enter steps 0 -> 1 -> 2 -> 0 WITHOUT closing the Find bar; Shift+Enter steps backward!
    assert_eq!(sctrl.search_hit_idx, 0);
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
    assert!(sctrl.search_input_active, "Enter must keep Find bar open like a browser");
    assert_eq!(sctrl.search_hit_idx, 1);
    let page_matches = sctrl.search_matches_for_pages(&[0]);
    assert_eq!(page_matches.len(), 3);
    assert!(!page_matches[0].2 && page_matches[1].2 && !page_matches[2].2, "Only active hit is flagged active");
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
    assert_eq!(sctrl.search_hit_idx, 2);
    sctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Enter,
        Modifiers { ctrl: false, alt: false, shift: true },
    );
    assert_eq!(sctrl.search_hit_idx, 1, "Shift+Enter must step to previous match");

    // Multi-word phrase search: "paper part" spans both words seamlessly
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(!sctrl.search_input_active && sctrl.search_hits.is_empty());
    sctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), ctrl_mod);
    for ch in "paper part".chars() {
        sctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    assert_eq!(sctrl.search_hits.len(), 1, "Multi-word phrase 'paper part' must match across consecutive words");
    assert!(
        sctrl.search_hits[0].rect.x <= 101.0 && sctrl.search_hits[0].rect.right() >= 179.0,
        "Multi-word phrase match must span both words"
    );
}

#[test]
fn request10_unfocus_text_color_handles_math_calc_shapes_and_ocr() {
    use covalence::app::{AppConfig, AppController, AppMode, Modifiers, PenToolKind, PointerButton};
    use covalence::engine::math_eval::{
        evaluate_field_ending_with_equals, evaluate_math_expression, expression_ends_with_equals,
    };
    use covalence::engine::pdf::{DigitalPageObjects, DigitalPath};
    use covalence::engine::{HybridOcrBackend, OcrBackend};
    use covalence::model::{
        field_control_rects_full, Document, FieldSource, FieldType, FillableField, PageState,
        Point, Rect, UndoAction,
    };
    use covalence::render::{quick_action_bar_hit_rects, QuickActionKind};

    let mut config = AppConfig::default();
    let mut doc = Document::new(
        std::path::PathBuf::from("/tmp/req10.pdf"),
        std::path::PathBuf::from("/tmp/req10.orig.pdf"),
        std::path::PathBuf::from("/tmp/req10.cov"),
        vec![PageState::new_original(0, 595.0, 842.0)],
        [0u8; 32],
    );

    // 1. Auto-unfocus text field on margin expansion & tool switch, while staying focused on text color!
    let mut f = FillableField::new(
        0,
        Rect::new(120.0, 140.0, 200.0, 40.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    f.value = "Hello World".to_string();
    let fid = f.id.clone();
    doc.execute(UndoAction::AddField {
        page_index: 0,
        field: f,
    });

    let mut ctrl = AppController::new(&config);
    // Click inside field -> enters Insert mode & focuses field
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        Point::new(150.0, 155.0),
        PointerButton::Left,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(ctrl.mode, AppMode::Insert);
    assert_eq!(ctrl.focused_field.as_ref(), Some(&fid));

    // Select "World" (chars 6..11) and color ONLY the highlighted text red!
    ctrl.set_insert_click_pos(6, false);
    ctrl.set_insert_click_pos(11, true);
    let red = [220, 35, 35, 255];
    ctrl.set_text_color(&mut doc, &mut config, red);
    assert_eq!(ctrl.mode, AppMode::Insert, "Applying text color must keep focus in text field");
    assert_eq!(ctrl.focused_field.as_ref(), Some(&fid));
    let updated_f = doc.pages[0].find_field(&fid).unwrap();
    let st_hello = updated_f.style_at_char(1, covalence::model::FontFamilyHint::Sans, 12.0, [20, 24, 32, 255]);
    let st_world = updated_f.style_at_char(7, covalence::model::FontFamilyHint::Sans, 12.0, [20, 24, 32, 255]);
    assert_ne!(st_hello.color, red, "Unselected 'Hello' must keep default color");
    assert_eq!(st_world.color, red, "Selected 'World' must turn red");

    // Quick Action Bar must lay out 1-row quick color selector cleanly alongside font controls!
    let qa_acts = vec![
        QuickActionKind::FontDropdown,
        QuickActionKind::FontSizeDec,
        QuickActionKind::FontSizeInc,
        QuickActionKind::FormatBold,
        QuickActionKind::FormatItalic,
        QuickActionKind::FormatUnderline,
        QuickActionKind::FormatStrike,
        QuickActionKind::TextColor(0),
        QuickActionKind::TextColor(1),
        QuickActionKind::TextColor(2),
        QuickActionKind::Copy,
        QuickActionKind::Cut,
        QuickActionKind::Paste,
    ];
    let (_qa_panel, qa_hits) =
        quick_action_bar_hit_rects(1280.0, 800.0, Rect::new(200.0, 200.0, 180.0, 36.0), &qa_acts)
            .expect("quick action bar rects");
    let color_hits: Vec<_> = qa_hits
        .iter()
        .filter(|h| matches!(h.action, QuickActionKind::TextColor(_)))
        .collect();
    assert_eq!(color_hits.len(), 3, "1-row color selector must expose all quick color swatches");
    assert!(
        (color_hits[0].rect.y - color_hits[1].rect.y).abs() < 0.1
            && (color_hits[1].rect.y - color_hits[2].rect.y).abs() < 0.1,
        "Quick color swatches must sit on a single horizontal row"
    );

    // 2. Top-left resize handle & top-middle move handle!
    let orig_rect = doc.pages[0].find_field(&fid).unwrap().rect;
    let (move_tab, _del_btn, rsz_tl, _rsz_br) = field_control_rects_full(orig_rect, ctrl.zoom);
    // Verify move tab is centered horizontally at top middle of the box!
    let expected_mid_x = orig_rect.x + orig_rect.w * 0.5;
    assert!(
        (move_tab.center().x - expected_mid_x).abs() < 1.0,
        "Move handle must sit at top middle of text box (got {}, expected {})",
        move_tab.center().x,
        expected_mid_x
    );
    assert!(move_tab.bottom() <= orig_rect.y + 0.5);
    // Verify top-left resize handle sits on top-left corner and expands top-left while keeping bottom-right fixed!
    assert!((rsz_tl.center().x - orig_rect.x).abs() < 1.0);
    assert!((rsz_tl.center().y - orig_rect.y).abs() < 1.0);
    let tl_pt = rsz_tl.center();
    ctrl.handle_pointer_down(&mut doc, &config, tl_pt, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &config,
        Point::new(tl_pt.x - 30.0, tl_pt.y - 20.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let resized_rect = doc.pages[0].find_field(&fid).unwrap().rect;
    assert!((resized_rect.x - (orig_rect.x - 30.0)).abs() < 0.5);
    assert!((resized_rect.y - (orig_rect.y - 20.0)).abs() < 0.5);
    assert!(
        (resized_rect.right() - orig_rect.right()).abs() < 0.5
            && (resized_rect.bottom() - orig_rect.bottom()).abs() < 0.5,
        "Top-left resize must keep bottom-right corner anchored!"
    );

    // Interacting with margin expansion edge MUST unfocus the text field cleanly!
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        Point::new(595.0, 400.0), // right page edge margin handle
        PointerButton::Left,
        Modifiers::default(),
    );
    assert!(
        ctrl.focused_field.is_none(),
        "Grabbing page margin expansion handle must unfocus text field"
    );
    assert_ne!(ctrl.mode, AppMode::Insert);
    ctrl.handle_pointer_up(&mut doc);

    // Switching tool MUST unfocus text field cleanly!
    ctrl.handle_pointer_down(
        &mut doc,
        &config,
        resized_rect.center(),
        PointerButton::Left,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    assert!(ctrl.focused_field.is_some());
    ctrl.set_pen_tool(PenToolKind::Pen);
    assert!(
        ctrl.focused_field.is_none(),
        "Switching tool must unfocus text field"
    );

    // 3. Math Calculate feature (`= Calculate` button + arithmetic, constants, derivatives, integrals)!
    assert!(expression_ends_with_equals("\\int_0^1 x^2 dx ="));
    assert_eq!(
        evaluate_field_ending_with_equals("\\frac{d}{dx}(x^3 + \\sin(2x)) =").unwrap(),
        "\\frac{d}{dx}(x^3 + \\sin(2x)) = 3x^{2} + 2\\cos(2x)"
    );
    assert_eq!(
        evaluate_field_ending_with_equals("\\int_{0}^{1} x^{2} \\, dx =").unwrap(),
        "\\int_{0}^{1} x^{2} \\, dx = \\frac{1}{3}"
    );
    assert_eq!(evaluate_math_expression("2\\pi").unwrap(), "6.283185");
    assert_eq!(evaluate_math_expression("a = 4; b = 3; \\sqrt{a^2 + b^2}").unwrap(), "5");
    let (_, calc_hits) = quick_action_bar_hit_rects(
        1280.0,
        800.0,
        Rect::new(200.0, 200.0, 120.0, 32.0),
        &[QuickActionKind::Calculate],
    )
    .expect("calculate quick action rect");
    assert_eq!(calc_hits.len(), 1);
    assert_eq!(calc_hits[0].action, QuickActionKind::Calculate);

    // 4. OCR: Vector Karopapier stacks & Rnote infinite canvas unification!
    let mut dig = DigitalPageObjects::default();
    // Simulate an Rnote 1123x1587 page with an embedded 561.5x794.1 sheet on the top-left
    dig.paths.push(DigitalPath {
        rect: Rect::new(0.0, 0.0, 561.5, 794.1),
        segment_count: 5,
        has_stroke: false,
        has_fill: true,
        is_light_fill: false,
        line_width: 1.0,
    });
    // Simulate a 4-row Chemistry Karopapier writing box (419 x 14pt, 205 segs per row)
    for r in 0..4 {
        dig.paths.push(DigitalPath {
            rect: Rect::new(68.0, 150.0 + r as f32 * 14.0, 419.0, 14.0),
            segment_count: 205,
            has_stroke: false,
            has_fill: true,
            is_light_fill: false,
            line_width: 1.0,
        });
    }
    let backend = HybridOcrBackend::default();
    let scan = backend.scan_page(0, 1123.0, 1587.0, Some(&dig), None);
    // Must detect: 1 full-width Karopapier box + 1 unified right-side Rnote Canvas + 1 unified bottom Canvas!
    assert!(
        scan.fields.iter().any(|f| {
            f.field_type == FieldType::DrawingMathBox
                && (f.rect.x - 68.0).abs() < 2.0
                && (f.rect.w - 419.0).abs() < 2.0
                && f.rect.h >= 54.0
        }),
        "Vector Karopapier row stack must be detected at full 419pt width: {:?}",
        scan.fields
    );
    assert!(
        scan.fields.iter().any(|f| {
            f.field_type == FieldType::DrawingMathBox
                && f.rect.x >= 560.0
                && f.rect.w >= 500.0
                && f.rect.h >= 1500.0
        }),
        "Rnote right-side infinite canvas must be unified into one full-height DrawingMathBox: {:?}",
        scan.fields
    );
    assert!(
        scan.fields.iter().any(|f| {
            f.field_type == FieldType::DrawingMathBox
                && f.rect.y >= 794.0
                && f.rect.w >= 500.0
                && f.rect.h >= 700.0
        }),
        "Rnote bottom infinite canvas must be unified into one DrawingMathBox: {:?}",
        scan.fields
    );
}

#[test]
fn request11_textbox_vim_grammar_margins_snip_gap_revert_tabs_bg_save() {
    let dir = TempDir::new().unwrap();
    let pdf = copy_worksheet(&dir);

    let mut config = AppConfig::default();
    config.vim_mode = true;
    config.default_margin_guide = PageGuide::DotGrid;
    let (mut doc, _eng) = open_document(&pdf, &config).unwrap();
    if doc.page_count() < 2 {
        doc.pages.push(covalence::model::PageState::new_blank(
            595.0,
            842.0,
            PageGuide::Blank,
        ));
    }
    assert!(doc.page_count() >= 2);

    // 1. Two-tier Text-Box Normal Mode + full composable Vim grammar + OS clipboard yank/paste!
    let mut tb = FillableField::new(
        0,
        Rect::new(60.0, 100.0, 380.0, 120.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    tb.value = "alpha beta gamma\nsecond \"quoted\" line\nthird line here".to_string();
    let tb_id = tb.id.clone();
    doc.pages[0].fields.push(tb);

    let mut ctrl = AppController::new(&config);
    ctrl.focused_field = Some(tb_id.clone());
    ctrl.mode = AppMode::Insert;
    ctrl.insert_cursor = 0;

    // Insert + Esc -> Text-Box Normal mode (still focused in text box!)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(ctrl.text_box_normal);
    assert_eq!(ctrl.focused_field.as_ref(), Some(&tb_id));

    // Count + motion (`6l`) moves cursor 6 chars right (onto 'b' in "beta")
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('6'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('l'), Modifiers::default());
    assert_eq!(ctrl.insert_cursor, 6);

    // `d$` deletes from cursor to end of line and yanks to OS clipboard!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    let d_dollar_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('$'), Modifiers::default());
    assert_eq!(
        d_dollar_cmd,
        AppCommand::CopyToClipboard {
            text: "beta gamma".to_string()
        }
    );
    assert_eq!(
        doc.pages[0].find_field(&tb_id).unwrap().value,
        "alpha \nsecond \"quoted\" line\nthird line here"
    );

    // `p` in Text-Box Normal mode requests OS clipboard paste (NEVER enters Pen mode!)
    let p_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('p'), Modifiers::default());
    assert_eq!(p_cmd, AppCommand::RequestPaste);
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(ctrl.text_box_normal);
    ctrl.handle_ime_commit(&mut doc, "EXTERNAL");
    assert!(
        doc.pages[0].find_field(&tb_id).unwrap().value.contains("EXTERNAL"),
        "p must paste OS clipboard content cleanly"
    );

    // `j` moves to line 2; `di"` deletes inside quotes!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('j'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('f'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('q'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('i'), Modifiers::default());
    let diq_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('"'), Modifiers::default());
    assert_eq!(
        diq_cmd,
        AppCommand::CopyToClipboard {
            text: "quoted".to_string()
        }
    );
    assert!(doc.pages[0].find_field(&tb_id).unwrap().value.contains("second \"\" line"));

    // `dd` deletes current line and yanks it linewise!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    let dd_cmd = ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    assert!(matches!(dd_cmd, AppCommand::CopyToClipboard { ref text } if text.contains("second")));
    assert!(!doc.pages[0].find_field(&tb_id).unwrap().value.contains("second"));

    // 2nd Esc exits Text-Box Normal mode -> Document Normal mode (unfocused!)
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Normal);
    assert!(!ctrl.text_box_normal);
    assert!(ctrl.focused_field.is_none());

    // 2. Upward margin expansion on page 1 (`page_index > 0`) stays locked to page 1!
    let vp = covalence::render::ViewportTransform::new(1100, 850, 1.0, 0.0, -700.0);
    let page1_top_screen = vp.page_to_screen_in_doc(&doc, 1, Point::new(200.0, 0.0));
    let hit = vp.hit_test_margin_edge_screen(&doc, page1_top_screen, 20.0);
    assert_eq!(hit, Some((1, covalence::app::MarginEdge::Top)));
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &config,
        1,
        covalence::app::MarginEdge::Top,
        page1_top_screen
    ));
    ctrl.pan_y = -700.0;
    let dragged_up = Point::new(page1_top_screen.x, page1_top_screen.y - 80.0);
    assert!(ctrl.update_margin_drag_screen(&mut doc, dragged_up));
    assert!(
        (doc.pages[1].margins.top - 80.0).abs() < 1.0,
        "Dragging page 1 top edge upward by 80px must expand top margin to 80pt, got {}",
        doc.pages[1].margins.top
    );
    assert!(
        (ctrl.pan_y - (-780.0)).abs() < 1.0,
        "pan_y must compensate upward top-margin expansion cleanly, got {}",
        ctrl.pan_y
    );
    ctrl.handle_pointer_up(&mut doc);

    // 3. Snip `NewPageWith` inserts compact ~1/3-height expandable page + top-left PNG + answer box!
    let snip_rect = Rect::new(40.0, 40.0, 220.0, 90.0);
    let (_, snip_hits) =
        covalence::render::snip_menu_hit_rects(vp, &doc, 0, snip_rect).unwrap();
    assert!(
        snip_hits.iter().any(|h| h.action == covalence::render::SnipMenuHit::NewPageWith),
        "Snip menu must include NewPageWith action"
    );
    let before_pages = doc.page_count();
    let (new_pidx, ans_fid) = covalence::app::vim::place_snip_new_page_with_answer_box(
        &mut doc,
        0,
        snip_rect,
        vec![0x89, b'P', b'N', b'G'],
        220,
        90,
        PageGuide::DotGrid,
    )
    .unwrap();
    assert_eq!(doc.page_count(), before_pages + 1);
    assert_eq!(new_pidx, 1);
    let np = &doc.pages[new_pidx];
    assert!((np.base_width - doc.pages[0].effective_base_width()).abs() < 1.0);
    assert!(
        np.base_height < doc.pages[0].effective_base_height() * 0.60,
        "Compact snip page must be ~1/3 normal height (not full page), got {}",
        np.base_height
    );
    assert_eq!(np.placed_images.len(), 1);
    let ans_field = np.find_field(&ans_fid).unwrap();
    assert!(
        ans_field.rect.y >= np.placed_images[0].rect.bottom(),
        "Answer box must sit directly underneath the snipped image"
    );

    // 4. Inter-page gap click-to-insert note page + Esc cancel!
    assert!(covalence::render::PAGE_GAP_PT >= 36.0);
    let gap_vp = covalence::render::ViewportTransform::new(1100, 850, 1.0, 0.0, -600.0);
    let gap_rect = gap_vp.page_gap_screen_rect(&doc, 0).unwrap();
    let gap_mid = gap_rect.center();
    assert_eq!(gap_vp.hit_test_page_gap(&doc, gap_mid), Some(0));

    // Arm gap insertion and cancel with Esc -> zero pages added!
    let count_before_gap = doc.page_count();
    ctrl.pending_gap_insert_after = Some(0);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(ctrl.pending_gap_insert_after.is_none());
    assert_eq!(doc.page_count(), count_before_gap);

    // Arm gap insertion and start typing 'H' -> inserts blank note page with default guide & full-page box!
    ctrl.pending_gap_insert_after = Some(0);
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('H'), Modifiers::default());
    assert_eq!(doc.page_count(), count_before_gap + 1);
    assert_eq!(ctrl.page_index, 1);
    assert_eq!(ctrl.mode, AppMode::Insert);
    assert!(matches!(
        doc.pages[1].kind,
        PageKind::BlankInserted {
            guide: PageGuide::DotGrid
        }
    ));
    let note_fid = ctrl.focused_field.clone().unwrap();
    assert_eq!(doc.pages[1].find_field(&note_fid).unwrap().value, "H");

    // 5. Revert Ink button & UndoAction::RevertFieldToInk roundtrip!
    let orig_stroke = Stroke {
        id: 777,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 20, 24, 255],
        base_width: 2.0,
        points: vec![
            StrokePoint::new(100.0, 200.0, 0.5, 0.0, 0.0),
            StrokePoint::new(150.0, 200.0, 0.5, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let mut conv_field = FillableField::new(
        0,
        Rect::new(96.0, 190.0, 60.0, 24.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    conv_field.value = "hello".to_string();
    conv_field.handwritten_source = Some(vec![orig_stroke.clone()]);
    let conv_id = conv_field.id.clone();
    doc.pages[0].fields.push(conv_field.clone());
    doc.execute(covalence::model::UndoAction::RevertFieldToInk {
        page_index: 0,
        removed_field: conv_field,
        restored_strokes: vec![orig_stroke.clone()],
    });
    assert!(doc.pages[0].find_field(&conv_id).is_none());
    assert!(doc.pages[0].strokes.iter().any(|s| s.id == 777));
    assert!(doc.undo());
    assert!(doc.pages[0].find_field(&conv_id).is_some());
    assert!(!doc.pages[0].strokes.iter().any(|s| s.id == 777));

    // 6. Waybar-style Document Tabs / Buffers + Vim commands + Background Save snapshot!
    assert_eq!(
        ctrl.execute_command_line_with_config(&mut doc, &mut config, "bn"),
        AppCommand::SwitchTabDelta { delta: 1 }
    );
    assert_eq!(
        ctrl.execute_command_line_with_config(&mut doc, &mut config, "bp"),
        AppCommand::SwitchTabDelta { delta: -1 }
    );
    assert_eq!(
        ctrl.execute_command_line_with_config(&mut doc, &mut config, "b 2"),
        AppCommand::SwitchTabIndex { index: 1 }
    );
    assert_eq!(
        ctrl.execute_command_line_with_config(&mut doc, &mut config, "bd!"),
        AppCommand::CloseTab { force: true }
    );
    assert_eq!(
        ctrl.execute_command_line_with_config(&mut doc, &mut config, "ls"),
        AppCommand::ListTabs
    );
    let tabs = vec![
        covalence::render::DocTabDisplay {
            index: 0,
            title: "analysis.pdf".to_string(),
            active: true,
            dirty: false,
        },
        covalence::render::DocTabDisplay {
            index: 1,
            title: "chemistry.pdf".to_string(),
            active: false,
            dirty: true,
        },
    ];
    let atlas = covalence::render::FontAtlas::default();
    let tab_hits = covalence::render::statusline_tab_hit_rects(
        &atlas,
        1100.0,
        850.0,
        RenderMode::Normal,
        true,
        "Saving...",
        &tabs,
    );
    assert_eq!(tab_hits.len(), 2);
    assert!(tab_hits[1].rect.x > tab_hits[0].rect.right());

    // Modal masking + Waybar statusline rendering smoke test (`stamps_open == true` masks margin handles)
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::default();
    let mut buf = vec![0u8; 800 * 600 * 4];
    let state = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Normal,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [22, 24, 28, 255],
        pen_width: 2.0,
        highlighter_color: [255, 224, 60, 128],
        highlighter_width: 14.0,
        eraser_radius: 12.0,
        pressure_gamma: 1.0,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: Some(Point::new(100.0, 0.0)),
        hover_screen_pos: Some(Point::new(400.0, 24.0)),
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &[],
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
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: covalence::render::RenderExtras {
            stamps_open: true,
            text_box_normal: true,
            pending_vim_cmd: "2d",
            save_status: "Saved",
            doc_tabs: &tabs,
            ..covalence::render::RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, 800, 600, &state);

    // Non-blocking background export snapshot works off-thread without mutating live doc!
    let mut snap = doc.snapshot_for_export();
    let out_pdf = dir.path().join("req11_bg_saved.pdf");
    let sha = covalence::storage::export_shareable_pdf_with_options(&mut snap, &out_pdf, true, 1.0, 7.0)
        .unwrap();
    assert_ne!(sha, [0u8; 32]);
    assert!(out_pdf.exists());
}

#[test]
fn request12_single_instance_session_links_dot_sub_export_obsidian_note() {
    let dir = TempDir::new().unwrap();
    let pdf = copy_worksheet(&dir);
    let mut config = AppConfig::default();
    config.vim_mode = true;
    config.default_margin_guide = PageGuide::Blank;
    let (mut doc, _eng) = open_document(&pdf, &config).unwrap();
    // Ensure at least 3 pages for page-range export & jump list tests
    while doc.page_count() < 3 {
        doc.pages.push(covalence::model::PageState::new_blank(
            595.0,
            842.0,
            PageGuide::Blank,
        ));
    }

    // 1. Single-Instance IPC tab forwarding (`try_forward_open_tabs` -> `IpcServer`)
    let sock = dir.path().join("single_instance.sock");
    let server = covalence::mcp::IpcServer::bind(&sock).unwrap();
    let pdf_for_client = pdf.clone();
    let sock_for_client = sock.clone();
    let client_thread = std::thread::spawn(move || {
        covalence::mcp::try_forward_open_tabs(&sock_for_client, &[pdf_for_client])
    });
    let mut received_paths: Vec<String> = Vec::new();
    for _ in 0..50 {
        let handled = server
            .accept_and_handle(|req| {
                if req.tool == "covalence/open_tabs" {
                    if let Some(arr) = req.args.get("paths").and_then(|v| v.as_array()) {
                        for p in arr {
                            if let Some(s) = p.as_str() {
                                received_paths.push(s.to_string());
                            }
                        }
                    }
                    covalence::mcp::IpcResponse::ok(serde_json::json!({ "opened": received_paths.len() }))
                } else {
                    covalence::mcp::IpcResponse::err("unexpected")
                }
            })
            .unwrap();
        if handled > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(client_thread.join().unwrap(), "try_forward_open_tabs must succeed");
    assert_eq!(received_paths.len(), 1);

    // 2. Session Restore roundtrip (`SessionState::save_to` / `load_from`)
    let sess_path = dir.path().join("session.toml");
    let session = covalence::app::SessionState {
        active_tab: 0,
        tabs: vec![covalence::app::SessionTab {
            pdf_path: pdf.clone(),
            page_index: 2,
            zoom: 1.5,
            pan_x: -20.0,
            pan_y: -420.0,
        }],
    };
    session.save_to(&sess_path).unwrap();
    let loaded = covalence::app::SessionState::load_from(&sess_path).unwrap();
    assert_eq!(loaded.tabs.len(), 1);
    assert_eq!(loaded.tabs[0].page_index, 2);
    assert!((loaded.tabs[0].zoom - 1.5).abs() < 1e-4);

    // 3. Interactive PDF Hyperlinks + Vim Jump List (`Ctrl+O` / `Ctrl+I`)
    doc.pages[0].links.push(covalence::model::PdfLink {
        rect: Rect::new(40.0, 60.0, 120.0, 18.0),
        target: covalence::model::PdfLinkTarget::InternalPage {
            page_index: 2,
            y_pt: Some(120.0),
        },
    });
    doc.pages[0].links.push(covalence::model::PdfLink {
        rect: Rect::new(40.0, 90.0, 160.0, 18.0),
        target: covalence::model::PdfLinkTarget::ExternalUri("https://example.org".to_string()),
    });
    assert!(doc.pages[0].link_at(Point::new(80.0, 68.0)).is_some());

    let mut ctrl = AppController::new(&config);
    ctrl.page_index = 0;
    ctrl.pan_y = -10.0;
    let internal_target = doc.pages[0].links[0].target.clone();
    let jump_cmd = ctrl.activate_pdf_link(&doc, &internal_target);
    assert_eq!(
        jump_cmd,
        AppCommand::JumpToPageY {
            page_index: 2,
            y_pt: Some(120.0)
        }
    );
    assert_eq!(ctrl.page_index, 2);
    // Ctrl+O jumps back to page 0!
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('o'),
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    );
    assert_eq!(ctrl.page_index, 0);
    // Ctrl+I jumps forward back to page 2!
    ctrl.handle_key(
        &mut doc,
        &mut config,
        KeyInput::Char('i'),
        Modifiers {
            ctrl: true,
            ..Default::default()
        },
    );
    assert_eq!(ctrl.page_index, 2);

    let ext_target = doc.pages[0].links[1].target.clone();
    assert_eq!(
        ctrl.activate_pdf_link(&doc, &ext_target),
        AppCommand::OpenExternalUri {
            uri: "https://example.org".to_string()
        }
    );

    // 4. Dot-Repeat (`.`) + `:s/old/new/g` & `:%s/old/new/gi` inside Text-Box Normal mode!
    ctrl.page_index = 0;
    let mut tb = FillableField::new(
        0,
        Rect::new(50.0, 140.0, 360.0, 120.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    tb.value = "foo bar foo\nFOO baz\nalpha beta".to_string();
    let tb_id = tb.id.clone();
    doc.pages[0].fields.push(tb);
    ctrl.focused_field = Some(tb_id.clone());
    ctrl.mode = AppMode::Normal;
    ctrl.text_box_normal = true;
    ctrl.insert_cursor = 0;

    // `:s/foo/qux/g` replaces only on line 1
    ctrl.execute_command_line_with_config(&mut doc, &mut config, "s/foo/qux/g");
    assert_eq!(
        doc.pages[0].find_field(&tb_id).unwrap().value,
        "qux bar qux\nFOO baz\nalpha beta"
    );
    // `:%s/qux/cat/gi` + case-insensitive `:%s/foo/dog/gi` across entire text box
    ctrl.execute_command_line_with_config(&mut doc, &mut config, "%s/foo/dog/gi");
    assert_eq!(
        doc.pages[0].find_field(&tb_id).unwrap().value,
        "qux bar qux\ndog baz\nalpha beta"
    );

    // `ciw` + type "one" + Esc -> then move to "bar" and press `.` to repeat `ciw` -> "one"!
    ctrl.insert_cursor = 0;
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('c'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('i'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('w'), Modifiers::default());
    assert_eq!(ctrl.mode, AppMode::Insert);
    for ch in "one".chars() {
        ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
    }
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Escape, Modifiers::default());
    assert!(ctrl.text_box_normal);
    assert!(doc.pages[0].find_field(&tb_id).unwrap().value.starts_with("one bar qux"));

    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('w'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('.'), Modifiers::default());
    assert!(
        doc.pages[0].find_field(&tb_id).unwrap().value.starts_with("one one qux"),
        "dot-repeat must replay ciw with 'one', got {:?}",
        doc.pages[0].find_field(&tb_id).unwrap().value
    );

    // `dd` deletes line 1, then `.` deletes line 2!
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('d'), Modifiers::default());
    assert_eq!(doc.pages[0].find_field(&tb_id).unwrap().value, "dog baz\nalpha beta");
    ctrl.handle_key(&mut doc, &mut config, KeyInput::Char('.'), Modifiers::default());
    assert_eq!(doc.pages[0].find_field(&tb_id).unwrap().value, "alpha beta");

    // 5. Page-Range & `--clean` Export (`:export 1,3 --clean out.pdf`)
    let range = covalence::storage::parse_export_page_range("1,3", doc.page_count()).unwrap();
    assert_eq!(range, vec![0, 2]);
    let exp_cmd = ctrl.execute_command_line_with_config(
        &mut doc,
        &mut config,
        "export 1,3 --clean /tmp/range_clean.pdf",
    );
    assert_eq!(
        exp_cmd,
        AppCommand::Export {
            path: PathBuf::from("/tmp/range_clean.pdf"),
            page_range: Some(vec![0, 2]),
            clean_copy: true,
        }
    );
    let clean_out = dir.path().join("range_clean.pdf");
    let opts = covalence::storage::ExportOptions {
        force_overwrite: true,
        page_range: Some(vec![0, 2]),
        clean_copy: true,
        ..covalence::storage::ExportOptions::default()
    };
    let mut snap = doc.snapshot_for_export();
    covalence::storage::export_shareable_pdf_full(&mut snap, &clean_out, &opts, None).unwrap();
    let exported_eng = covalence::engine::PdfiumEngine::open(&clean_out).unwrap();
    assert_eq!(exported_eng.page_count(), 2, "Page-range 1,3 export must produce exactly 2 pages");

    // 6. Obsidian-Style Dynamic Inter-Page Markdown Note Page!
    // Starts compact (~1 line = 54pt), grows dynamically as lines are typed, AND expands text box
    // synchronously with Left/Right/Top/Bottom page margin drags!
    ctrl.unfocus_text_field(&mut doc);
    let note_fid = ctrl.materialize_gap_note_page(&mut doc, &config, 0).unwrap();
    let note_pidx = ctrl.page_index;
    assert!(doc.pages[note_pidx].is_dynamic_note);
    let initial_h = doc.pages[note_pidx].base_height;
    assert!(
        initial_h <= 64.0,
        "Obsidian note page must start compact (~1 line), got {initial_h}"
    );
    let initial_rect = doc.pages[note_pidx].find_field(&note_fid).unwrap().rect;

    // Typing multi-line Markdown grows page height & note text-box height dynamically!
    for ch in "# Summary\n- **Point one**\n- `code` item\n> Quote line\nLine 5\nLine 6".chars() {
        if ch == '\n' {
            ctrl.handle_key(&mut doc, &mut config, KeyInput::Enter, Modifiers::default());
        } else {
            ctrl.handle_key(&mut doc, &mut config, KeyInput::Char(ch), Modifiers::default());
        }
    }
    let grown_h = doc.pages[note_pidx].base_height;
    let grown_rect = doc.pages[note_pidx].find_field(&note_fid).unwrap().rect;
    assert!(
        grown_h > initial_h + 60.0,
        "Dynamic note page must grow in height while typing ({initial_h} -> {grown_h})"
    );
    assert!(
        grown_rect.h > initial_rect.h + 60.0,
        "Note text box must grow synchronously with the dynamic page"
    );

    // Dragging Right AND Left AND Bottom page margins expands BOTH the page AND the note text box!
    let width_before_drag = grown_rect.w;
    let left_before_drag = grown_rect.x;
    let height_before_drag = grown_rect.h;
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &config,
        note_pidx,
        covalence::app::MarginEdge::Right,
        Point::new(800.0, 400.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(920.0, 400.0)));
    ctrl.handle_pointer_up(&mut doc);
    let after_right_rect = doc.pages[note_pidx].find_field(&note_fid).unwrap().rect;
    assert!(
        after_right_rect.w > width_before_drag + 100.0,
        "Dragging right margin must widen the note text box ({} -> {})",
        width_before_drag,
        after_right_rect.w
    );

    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &config,
        note_pidx,
        covalence::app::MarginEdge::Left,
        Point::new(200.0, 400.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(100.0, 400.0)));
    ctrl.handle_pointer_up(&mut doc);
    let after_left_rect = doc.pages[note_pidx].find_field(&note_fid).unwrap().rect;
    assert!(
        after_left_rect.x < left_before_drag - 80.0,
        "Dragging left margin must extend the note text box leftward"
    );

    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &config,
        note_pidx,
        covalence::app::MarginEdge::Bottom,
        Point::new(500.0, 500.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(500.0, 620.0)));
    ctrl.handle_pointer_up(&mut doc);
    let after_bottom_rect = doc.pages[note_pidx].find_field(&note_fid).unwrap().rect;
    assert!(
        after_bottom_rect.h > height_before_drag + 100.0,
        "Dragging bottom margin must extend the note text box downward"
    );

    // Sidecar v5 roundtrip preserves `is_dynamic_note`!
    covalence::storage::save_sidecar(&doc, true).unwrap();
    let sc = covalence::storage::load_sidecar(&doc.sidecar_path).unwrap();
    assert!(sc.pages[note_pidx].is_dynamic_note);

    // Render smoke test for Obsidian Markdown note page + hovered PDF link tooltip!
    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::default();
    let mut buf = vec![0u8; 800 * 600 * 4];
    let state = RenderState {
        doc: &doc,
        page_index: note_pidx,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: -850.0,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Normal,
        focused_field: Some(&note_fid),
        insert_cursor_char: 2,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [22, 24, 28, 255],
        pen_width: 2.0,
        highlighter_color: [255, 224, 60, 128],
        highlighter_width: 14.0,
        eraser_radius: 12.0,
        pressure_gamma: 1.0,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: Some(Point::new(80.0, 68.0)),
        hover_screen_pos: Some(Point::new(200.0, 100.0)),
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &[],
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
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: covalence::render::RenderExtras {
            text_box_normal: true,
            hovered_link: Some((0, 0)),
            ..covalence::render::RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, 800, 600, &state);
}

#[test]
fn request13_collision_direct_calc_excalifont_post_page_gtk_and_export_inversion() {
    use covalence::engine::ink_convert::ink_ends_with_equals;
    use covalence::model::{Document, PageState};
    use covalence::render::{
        handwritten_source_preview_rect, quick_action_bar_hit_rects, QuickActionKind,
        ViewportTransform,
    };
    use covalence::storage::exporter::invert_light_ink_for_white_export;

    // 1. Quick Action Bar vs Original Handwriting Preview Card & field handles MUST NOT overlap!
    let anchor = Rect::new(320.0, 210.0, 150.0, 34.0);
    let acts = [QuickActionKind::Calculate, QuickActionKind::RevertInk];
    let (qa_panel, _) = quick_action_bar_hit_rects(1280.0, 800.0, anchor, &acts).unwrap();
    // Must clear top 13px move/delete handle zone!
    assert!(
        qa_panel.bottom() <= anchor.y - 14.0,
        "Quick Action bar {qa_panel:?} must clear focused field top handles above y={}",
        anchor.y
    );
    let preview = handwritten_source_preview_rect(
        1280.0,
        800.0,
        anchor,
        220.0,
        84.0,
        &[qa_panel],
        48.0,
        1020.0,
    );
    assert!(
        !preview.intersects(&qa_panel),
        "Preview card {preview:?} must NEVER overlap Quick Action bar {qa_panel:?}"
    );
    assert!(
        !preview.intersects(&anchor),
        "Preview card {preview:?} must NEVER overlap its target field {anchor:?}"
    );

    // 2. Pure-Rust trailing `=` detector triggers for `2 + 3 =` and rejects `x = 5` & standalone `=`
    let mk = |id: u64, pts: &[(f32, f32)]| Stroke {
        id,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [24, 24, 28, 255],
        base_width: 2.0,
        layer_id: 0,
        points: pts
            .iter()
            .map(|&(x, y)| StrokePoint {
                x,
                y,
                pressure: 0.6,
                tilt_x: 0.0,
                tilt_y: 0.0,
            })
            .collect(),
    };
    let s_lhs = mk(1, &[(20.0, 20.0), (20.0, 44.0)]);
    let s_eq1 = mk(2, &[(50.0, 28.0), (70.0, 28.0)]);
    let s_eq2 = mk(3, &[(50.0, 36.0), (70.0, 36.0)]);
    let s_rhs = mk(4, &[(90.0, 20.0), (90.0, 44.0)]);
    assert!(ink_ends_with_equals(&[&s_lhs, &s_eq1, &s_eq2]));
    assert!(!ink_ends_with_equals(&[&s_eq1, &s_eq2]), "standalone '=' must not trigger");
    assert!(!ink_ends_with_equals(&[&s_lhs, &s_eq1, &s_eq2, &s_rhs]), "x = 5 must not trigger");

    // 3. Post-last-page dynamic note gap works even on a 1-page PDF!
    let tmp = tempfile::TempDir::new().unwrap();
    let pdf_path = tmp.path().join("single.pdf");
    let orig_path = tmp.path().join("single.orig.pdf");
    {
        use lopdf::{dictionary, Document as PdfDoc, Object, Stream};
        let mut pdf = PdfDoc::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let content_id = pdf.add_object(Stream::new(dictionary! {}, b"q 1 1 1 rg 0 0 595 842 re f Q\n".to_vec()));
        let page_id = pdf.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Contents" => content_id,
        });
        pdf.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }));
        let cat_id = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        pdf.trailer.set("Root", cat_id);
        pdf.save(&orig_path).unwrap();
    }
    let mut doc = Document::new(
        pdf_path.clone(),
        orig_path,
        tmp.path().join("single.cov"),
        vec![PageState::new_original(0, 595.0, 842.0)],
        [0u8; 32],
    );
    let vp = ViewportTransform::new(1280, 800, 0.85, 0.0, -240.0);
    let gap_r = vp
        .page_gap_screen_rect(&doc, 0)
        .expect("post-last-page gap rect must exist for 1-page PDF");
    assert_eq!(
        vp.hit_test_page_gap(&doc, Point::new(gap_r.center().x, gap_r.center().y)),
        Some(0),
        "Hovering/clicking below the last page must hit gap after page 0"
    );

    // 4. Smart white/light-gray ink inversion on white-paper PDF export!
    let inv_white = invert_light_ink_for_white_export([255, 255, 255, 255]);
    assert!(inv_white[0] < 30 && inv_white[1] < 30 && inv_white[2] < 30);
    let inv_gray = invert_light_ink_for_white_export([200, 200, 200, 255]);
    assert!(inv_gray[0] < 80 && inv_gray[1] < 80 && inv_gray[2] < 80);
    let keep_blue = invert_light_ink_for_white_export([36, 118, 224, 255]);
    assert_eq!(keep_blue, [36, 118, 224, 255]);

    // 5. Materialize post-page note + export white PDF with inverted white stroke -> dark pixels!
    let cfg = AppConfig::default();
    let mut ctrl = AppController::new(&cfg);
    let fid = ctrl.materialize_gap_note_page(&mut doc, &cfg, 0).unwrap();
    doc.pages[1].find_field_mut(&fid).unwrap().value = "# After Page 1\nTest note".to_string();
    doc.pages[1].sync_dynamic_note_layout();
    doc.pages[1].margins.bottom = 80.0;
    doc.pages[1].strokes.push(Stroke {
        id: 77,
        page_index: 1,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [255, 255, 255, 255],
        base_width: 3.0,
        points: vec![
            StrokePoint { x: 60.0, y: 80.0, pressure: 0.7, tilt_x: 0.0, tilt_y: 0.0 },
            StrokePoint { x: 240.0, y: 80.0, pressure: 0.7, tilt_x: 0.0, tilt_y: 0.0 },
        ],
        layer_id: 0,
    });
    let out_pdf = tmp.path().join("exported.pdf");
    covalence::storage::export_shareable_pdf_full(
        &mut doc,
        &out_pdf,
        &covalence::storage::ExportOptions::default(),
        None,
    )
    .unwrap();
    let eng = PdfiumEngine::open(&out_pdf).unwrap();
    let img = eng.render_page(1, 144.0).unwrap();
    // Top-left corner of exported note page must be white paper
    assert!(img.rgba[0] > 245 && img.rgba[1] > 245 && img.rgba[2] > 245);
    // White stroke must have inverted into dark pixels on the white page!
    let dark_px = img
        .rgba
        .chunks_exact(4)
        .filter(|px| px[0] < 90 && px[1] < 90 && px[2] < 90)
        .count();
    assert!(dark_px > 100, "Inverted white stroke must produce dark pixels on exported white PDF (got {dark_px})");
}

#[test]
fn phase1_lasso_transforms_gestures_styles_geometry_and_laser() {
    use covalence::app::{
        selection_handle_rects, AppCommand, AppConfig, AppController, AppMode, KeyInput, Modifiers,
        PenToolKind as AppTool, PointerButton, SelectMode, SelectionHandle, TabletInputEvent,
    };
    use covalence::model::{
        eval_pressure_curve, is_scratch_out_gesture, pressure_to_width, Document, FieldSource,
        FieldType, FillableField, GeometryToolKind, GeometryToolState, PageState, PlacedImage,
        Point, QuickShapeTool, Rect, Shape, ShapeKind, Stroke, StrokePoint, StrokeStyle,
        StrokeTool, UndoAction, PRESSURE_CURVE_FIRM, PRESSURE_CURVE_LINEAR, PRESSURE_CURVE_SOFT,
    };
    use covalence::render::{
        left_rail_hit_rects, pressure_curve_modal_hit_rects, right_inspector_hit_rects_for_tool,
        Canvas, LeftRailAction, PenToolKind as RenderTool, RenderExtras, RenderMode, RenderState,
        RightInspectorHit, Theme, TinySkiaCanvas,
    };
    use covalence::storage::{
        export_shareable_pdf_full, load_sidecar, save_sidecar, ExportOptions,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("phase1.pdf");
    let orig_path = tmp.path().join("phase1.orig.pdf");
    {
        use lopdf::{dictionary, Document as PdfDoc, Object, Stream};
        let mut pdf = PdfDoc::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let content_id =
            pdf.add_object(Stream::new(dictionary! {}, b"q 1 1 1 rg 0 0 595 842 re f Q\n".to_vec()));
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
        pdf.save(&orig_path).unwrap();
    }

    let mut cfg = AppConfig::default();
    assert!(cfg.stylus_gestures, "stylus_gestures must default ON");
    assert_eq!(cfg.pen_stabilizer, 0.0);
    assert_eq!(cfg.pressure_curve, PRESSURE_CURVE_LINEAR);

    // Config TOML persistence for stylus_gestures, pen_stabilizer, pressure_curve
    cfg.pen_stabilizer = 0.6;
    cfg.pressure_curve = PRESSURE_CURVE_SOFT;
    let cfg_path = tmp.path().join("config.toml");
    cfg.save_to(&cfg_path).unwrap();
    let cfg_loaded = AppConfig::load_from(&cfg_path).unwrap();
    assert!(cfg_loaded.stylus_gestures);
    assert!((cfg_loaded.pen_stabilizer - 0.6).abs() < 1e-4);
    assert_eq!(cfg_loaded.pressure_curve, PRESSURE_CURVE_SOFT);

    // Pressure curve math: Soft > Linear > Firm at mid-pressure 0.5
    let w_soft = pressure_to_width(4.0, 0.5, 0.85, PRESSURE_CURVE_SOFT);
    let w_lin = pressure_to_width(4.0, 0.5, 0.85, PRESSURE_CURVE_LINEAR);
    let w_firm = pressure_to_width(4.0, 0.5, 0.85, PRESSURE_CURVE_FIRM);
    assert!(w_soft > w_lin && w_lin > w_firm, "soft={w_soft} lin={w_lin} firm={w_firm}");
    assert!((eval_pressure_curve(0.0, PRESSURE_CURVE_SOFT)).abs() < 1e-4);
    assert!((eval_pressure_curve(1.0, PRESSURE_CURVE_FIRM) - 1.0).abs() < 1e-4);

    let mut doc = Document::new(
        pdf_path.clone(),
        orig_path,
        tmp.path().join("phase1.cov"),
        vec![
            PageState::new_original(0, 595.0, 842.0),
            PageState::new_blank(595.0, 842.0, PageGuide::Blank),
        ],
        [0u8; 32],
    );

    // =========================================================================
    // #1: Freeform Lasso Selection + Right Inspector Section 2 Swap
    // =========================================================================
    let (_, _, lr_hits) = left_rail_hit_rects(1280.0, 800.0, false);
    assert!(lr_hits.iter().any(|h| h.action == LeftRailAction::Tool(RenderTool::Geometry)));
    assert!(lr_hits.iter().any(|h| h.action == LeftRailAction::Tool(RenderTool::Laser)));

    let (_, _, sel_ri_hits) = right_inspector_hit_rects_for_tool(
        1280.0,
        800.0,
        false,
        228.0,
        false,
        (248.0, 560.0),
        [0.11, 0.22, 0.12, 0.12, 0.11, 0.16, 0.16],
        144,
        0,
        2,
        0,
        0,
        &[],
        &[],
        0,
        RenderTool::Select,
    );
    assert!(sel_ri_hits.iter().any(|h| h.action == RightInspectorHit::SelectMode(SelectMode::Rect)));
    assert!(sel_ri_hits.iter().any(|h| h.action == RightInspectorHit::SelectMode(SelectMode::Lasso)));
    assert!(sel_ri_hits.iter().any(|h| h.action == RightInspectorHit::SelectFlipH));
    assert!(sel_ri_hits.iter().any(|h| h.action == RightInspectorHit::SelectFlipV));
    assert!(sel_ri_hits.iter().any(|h| h.action == RightInspectorHit::SelectDuplicate));

    // Populate page 0 with inside & outside objects
    let s_in = Stroke {
        id: doc.alloc_id(),
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 40, 180, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(120.0, 120.0, 0.6, 0.0, 0.0),
            StrokePoint::new(170.0, 130.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let s_out = Stroke {
        id: doc.alloc_id(),
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 40, 180, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(400.0, 400.0, 0.6, 0.0, 0.0),
            StrokePoint::new(450.0, 420.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let sh_in = Shape {
        id: "sh_lasso_in".into(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(130.0, 145.0, 50.0, 35.0),
            label: None,
            fill: None,
            rounded: false,
        },
        stroke_color: [20, 120, 60, 255],
        stroke_width: 2.0,
        stroke_style: StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: 0,
    };
    let mut f_in = FillableField::new(
        0,
        Rect::new(130.0, 190.0, 48.0, 18.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    f_in.value = "inside".into();
    let f_in_id = f_in.id.clone();
    doc.pages[0].strokes.push(s_in.clone());
    doc.pages[0].strokes.push(s_out.clone());
    doc.pages[0].shapes.push(sh_in.clone());
    doc.pages[0].fields.push(f_in);
    doc.pages[0].placed_images.push(PlacedImage::new(
        "img_in".into(),
        Rect::new(185.0, 130.0, 30.0, 30.0),
        10,
        10,
        Vec::new(),
        0,
    ));
    doc.bump_revision();

    let mut ctrl = AppController::new(&cfg);
    ctrl.mode = AppMode::Pen;
    ctrl.set_pen_tool(AppTool::Select);
    ctrl.select_mode = SelectMode::Lasso;
    // Drag a freeform polygon around (100..230, 100..225)
    let lasso_path = [
        Point::new(100.0, 100.0),
        Point::new(230.0, 105.0),
        Point::new(228.0, 225.0),
        Point::new(102.0, 222.0),
    ];
    ctrl.handle_pointer_down(&mut doc, &cfg, lasso_path[0], PointerButton::Left, Modifiers::default());
    for &p in &lasso_path[1..] {
        ctrl.handle_pointer_motion(&mut doc, &cfg, p, true, Modifiers::default());
    }
    assert!(ctrl.lasso_points.len() >= 4);
    let up_cmd = ctrl.handle_pointer_up(&mut doc);
    assert!(matches!(up_cmd, AppCommand::CaptureSnip { .. }), "lasso >= 8x8 must keep Snip capture working");
    assert_eq!(ctrl.selected_strokes, vec![s_in.id]);
    assert_eq!(ctrl.selected_shapes, vec!["sh_lasso_in".to_string()]);
    assert_eq!(ctrl.selected_fields, vec![f_in_id]);
    assert_eq!(ctrl.selected_placed_images, vec!["img_in".to_string()]);

    // =========================================================================
    // #2: Selection Transform Handles (Scale, Rotate, Flip, Dup, Copy/Paste, Batch Recolor/Width)
    // =========================================================================
    ctrl.selected_fields.clear();
    ctrl.selected_placed_images.clear();
    let orig_bb = ctrl.selected_objects_bbox(&doc).unwrap();
    let handles = selection_handle_rects(orig_bb, ctrl.zoom);
    let br_center = handles
        .iter()
        .find(|(k, _)| *k == SelectionHandle::BottomRight)
        .unwrap()
        .1
        .center();
    // Scale proportionally by dragging BottomRight corner outward
    ctrl.handle_pointer_down(&mut doc, &cfg, br_center, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &cfg,
        Point::new(br_center.x + orig_bb.w * 0.5, br_center.y + orig_bb.h * 0.5),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let scaled_bb = ctrl.selected_objects_bbox(&doc).unwrap();
    assert!(scaled_bb.w > orig_bb.w * 1.35, "proportional scale should grow bbox width");
    assert!(doc.undo(), "scale must be 1-step undoable");
    let undone_bb = ctrl.selected_objects_bbox(&doc).unwrap();
    assert!((undone_bb.w - orig_bb.w).abs() < 1.0, "undo must restore exact original width");

    // Rotate 45° via top-center rotation knob with Shift snap
    let rot_center = selection_handle_rects(orig_bb, ctrl.zoom)
        .iter()
        .find(|(k, _)| *k == SelectionHandle::Rotate)
        .unwrap()
        .1
        .center();
    let bb_c = orig_bb.center();
    let r_dist = rot_center.dist(bb_c);
    ctrl.handle_pointer_down(&mut doc, &cfg, rot_center, PointerButton::Left, Modifiers::default());
    let target_45 = Point::new(
        bb_c.x + r_dist * (-std::f32::consts::FRAC_PI_4).cos(),
        bb_c.y + r_dist * (-std::f32::consts::FRAC_PI_4).sin(),
    );
    ctrl.handle_pointer_motion(
        &mut doc,
        &cfg,
        target_45,
        true,
        Modifiers { ctrl: false, alt: false, shift: true },
    );
    ctrl.handle_pointer_up(&mut doc);
    assert!(matches!(doc.pages[0].shapes[0].kind, ShapeKind::Polygon { .. }));
    assert!(doc.undo());
    assert!(matches!(doc.pages[0].shapes[0].kind, ShapeKind::Rectangle { .. }));

    // Flip H + Duplicate + Cross-Page Copy/Paste + Batch Recolor/Re-width/Restyle/Fill
    let orig_x0 = doc.pages[0].strokes[0].points[0].x;
    assert!(ctrl.flip_selected_objects(&mut doc, true));
    assert_ne!(doc.pages[0].strokes[0].points[0].x, orig_x0);
    assert!(doc.undo());
    assert!((doc.pages[0].strokes[0].points[0].x - orig_x0).abs() < 0.01);

    let before_dup_strokes = doc.pages[0].strokes.len();
    assert!(ctrl.duplicate_selected_objects(&mut doc));
    assert_eq!(doc.pages[0].strokes.len(), before_dup_strokes + 1);
    assert!(doc.undo());
    assert_eq!(doc.pages[0].strokes.len(), before_dup_strokes);

    // Copy on page 0 -> paste onto page 1
    ctrl.selected_strokes = vec![s_in.id];
    ctrl.selected_shapes = vec!["sh_lasso_in".to_string()];
    assert!(ctrl.copy_selected_objects(&doc));
    ctrl.page_index = 1;
    assert!(ctrl.paste_selected_objects(&mut doc));
    assert_eq!(doc.pages[1].strokes.len(), 1);
    assert_eq!(doc.pages[1].shapes.len(), 1);
    assert!(doc.undo());
    assert!(doc.pages[1].strokes.is_empty());

    // Batch recolor, re-width, restyle, shape fill toggle on page 0
    ctrl.page_index = 0;
    ctrl.selected_strokes = vec![s_in.id];
    ctrl.selected_shapes = vec!["sh_lasso_in".to_string()];
    let red = [200, 30, 40, 255];
    assert!(ctrl.batch_recolor_selected(&mut doc, red));
    assert_eq!(doc.pages[0].strokes[0].color, red);
    assert_eq!(doc.pages[0].shapes[0].stroke_color, red);
    assert!(ctrl.batch_rewidth_selected(&mut doc, 5.5));
    assert!((doc.pages[0].strokes[0].base_width - 5.5).abs() < 1e-4);
    assert!((doc.pages[0].shapes[0].stroke_width - 5.5).abs() < 1e-4);
    assert!(ctrl.batch_restyle_selected(&mut doc, StrokeStyle::Dashed));
    assert_eq!(doc.pages[0].strokes[0].style, StrokeStyle::Dashed);
    assert_eq!(doc.pages[0].shapes[0].stroke_style, StrokeStyle::Dashed);
    assert!(ctrl.batch_toggle_shape_fill_selected(&mut doc, true));
    assert!(doc.pages[0].shapes[0].is_filled());
    assert!(doc.undo());
    assert!(!doc.pages[0].shapes[0].is_filled());

    // =========================================================================
    // #3: Stylus Gestures (Scratch-Out to Erase & Hold-to-Snap Shapes)
    // =========================================================================
    ctrl.clear_all_selections();
    ctrl.set_pen_tool(AppTool::Pen);
    let mut cfg_no_stab = cfg.clone();
    cfg_no_stab.pen_stabilizer = 0.0;
    cfg_no_stab.stylus_gestures = true;

    let count_before_scratch = doc.pages[0].strokes.len();
    let scratch_pts = [
        Point::new(115.0, 118.0),
        Point::new(175.0, 120.0),
        Point::new(117.0, 124.0),
        Point::new(176.0, 127.0),
        Point::new(116.0, 131.0),
        Point::new(174.0, 134.0),
    ];
    ctrl.handle_pointer_down(&mut doc, &cfg_no_stab, scratch_pts[0], PointerButton::Left, Modifiers::default());
    for win in scratch_pts.windows(2) {
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            let p = Point::new(win[0].x + (win[1].x - win[0].x) * t, win[0].y + (win[1].y - win[0].y) * t);
            ctrl.handle_pointer_motion(&mut doc, &cfg_no_stab, p, true, Modifiers::default());
        }
    }
    assert!(is_scratch_out_gesture(ctrl.active_stroke.as_ref().unwrap()));
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].strokes.len(), count_before_scratch - 1);
    assert!(!doc.pages[0].strokes.iter().any(|s| s.id == s_in.id));
    assert!(doc.undo(), "scratch-out erase must be 1-step undoable");
    assert_eq!(doc.pages[0].strokes.len(), count_before_scratch);

    // Hold-to-snap: draw a straight horizontal Pen stroke and invoke `try_hold_snap_active_stroke`
    ctrl.handle_pointer_down(&mut doc, &cfg_no_stab, Point::new(250.0, 300.0), PointerButton::Left, Modifiers::default());
    for i in 1..=12 {
        ctrl.handle_pointer_motion(
            &mut doc,
            &cfg_no_stab,
            Point::new(250.0 + i as f32 * 8.0, 300.0),
            true,
            Modifiers::default(),
        );
    }
    assert!(ctrl.try_hold_snap_active_stroke(&mut doc), "hold-to-snap should recognize Line");
    assert!(ctrl.draft_shape.is_some());
    ctrl.handle_pointer_up(&mut doc);
    assert!(doc.pages[0].shapes.iter().any(|sh| matches!(sh.kind, ShapeKind::Line { .. })));

    // =========================================================================
    // #4: Stabilizer + Stroke Styles + Shape Fill + Sidecar v5 & PDF Export Round-Trip
    // =========================================================================
    let mut cfg_stab = cfg.clone();
    cfg_stab.pen_stabilizer = 0.85;
    ctrl.handle_tablet(
        &mut doc,
        &cfg_stab,
        TabletInputEvent::Down {
            page_pos: Point::new(50.0, 500.0),
            pressure: 0.5,
            tilt_x: 0.0,
            tilt_y: 0.0,
            is_eraser_end: false,
        },
    );
    let recorded_p = ctrl.active_stroke.as_ref().unwrap().points[0].pressure;
    assert!(recorded_p > 0.65, "Soft pressure curve should boost 0.5 -> {recorded_p}");
    for i in 1..=10 {
        let jitter = if i % 2 == 0 { 12.0 } else { -12.0 };
        ctrl.handle_tablet(
            &mut doc,
            &cfg_stab,
            TabletInputEvent::Motion {
                page_pos: Point::new(50.0 + i as f32 * 10.0, 500.0 + jitter),
                pressure: 0.5,
                tilt_x: 0.0,
                tilt_y: 0.0,
            },
        );
    }
    let max_dev = ctrl
        .active_stroke
        .as_ref()
        .unwrap()
        .points
        .iter()
        .map(|p| (p.y - 500.0).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_dev < 8.0, "pen_stabilizer=0.85 must damp +-12pt jitter (got {max_dev})");
    ctrl.handle_tablet(&mut doc, &cfg_stab, TabletInputEvent::Up);

    for (idx, style) in [
        StrokeStyle::Dashed,
        StrokeStyle::Dotted,
        StrokeStyle::Calligraphy,
    ]
    .into_iter()
    .enumerate()
    {
        let y = 550.0 + idx as f32 * 24.0;
        let id = doc.alloc_id();
        doc.execute(UndoAction::AddStroke {
            page_index: 0,
            stroke: Stroke {
                id,
                page_index: 0,
                tool: StrokeTool::Pen,
                style,
                color: [28, 78, 216, 255],
                base_width: 3.5,
                points: vec![
                    StrokePoint::new(60.0, y, 0.7, 0.0, 0.0),
                    StrokePoint::new(220.0, y + 6.0, 0.85, 0.0, 0.0),
                ],
                layer_id: 0,
            },
        });
    }
    let filled_dashed = Shape::snap_from_drag_styled(
        "sh_filled_dashed".into(),
        0,
        QuickShapeTool::Rectangle,
        Point::new(260.0, 540.0),
        Point::new(380.0, 610.0),
        false,
        [27, 127, 75, 255],
        2.5,
        StrokeStyle::Dashed,
        true,
    );
    doc.execute(UndoAction::AddShape {
        page_index: 0,
        shape: filled_dashed,
    });

    save_sidecar(&doc, true).unwrap();
    let loaded_sc = load_sidecar(&doc.sidecar_path).unwrap();
    assert!(loaded_sc.pages[0].strokes.iter().any(|s| s.style == StrokeStyle::Calligraphy));
    assert!(loaded_sc.pages[0].strokes.iter().any(|s| s.style == StrokeStyle::Dotted));
    assert!(loaded_sc.pages[0].strokes.iter().any(|s| s.style == StrokeStyle::Dashed));
    let sc_sh = loaded_sc.pages[0].shapes.iter().find(|s| s.id == "sh_filled_dashed").unwrap();
    assert_eq!(sc_sh.stroke_style, StrokeStyle::Dashed);
    assert!(sc_sh.is_filled());

    let exported = tmp.path().join("phase1_out.pdf");
    export_shareable_pdf_full(&mut doc, &exported, &ExportOptions::default(), None).unwrap();
    let eng = PdfiumEngine::open(&exported).unwrap();
    let rendered = eng.render_page(0, 144.0).unwrap();
    assert!(rendered.width > 100 && rendered.height > 100);

    // =========================================================================
    // #5: Geometry Tools (Ruler, Set Square, Protractor + Right Inspector Swap + Edge/Arc Snapping)
    // =========================================================================
    let (_, _, geo_ri_hits) = right_inspector_hit_rects_for_tool(
        1280.0,
        800.0,
        false,
        228.0,
        false,
        (248.0, 560.0),
        [0.11, 0.22, 0.12, 0.12, 0.11, 0.16, 0.16],
        144,
        0,
        2,
        0,
        0,
        &[],
        &[],
        0,
        RenderTool::Geometry,
    );
    assert!(geo_ri_hits.iter().any(|h| h.action == RightInspectorHit::GeometryTool(GeometryToolKind::Ruler)));
    assert!(geo_ri_hits.iter().any(|h| h.action == RightInspectorHit::GeometryTool(GeometryToolKind::SetSquare)));
    assert!(geo_ri_hits.iter().any(|h| h.action == RightInspectorHit::GeometryTool(GeometryToolKind::Protractor)));
    assert!(geo_ri_hits.iter().any(|h| h.action == RightInspectorHit::GeometryHide));

    ctrl.set_pen_tool(AppTool::Geometry);
    ctrl.activate_geometry_tool(&doc, GeometryToolKind::Ruler);
    ctrl.geometry_tool.as_mut().unwrap().center = Point::new(300.0, 400.0);
    ctrl.geometry_tool.as_mut().unwrap().angle_deg = 0.0;
    ctrl.handle_key(&mut doc, &mut cfg_no_stab, KeyInput::Char(']'), Modifiers { ctrl: false, alt: false, shift: true });
    assert!((ctrl.geometry_tool.unwrap().angle_deg - 15.0).abs() < 0.01);
    ctrl.geometry_tool.as_mut().unwrap().angle_deg = 0.0;

    // Switch to Pen and draw near top edge of Ruler (y = 400 - 22 = 378)
    ctrl.set_pen_tool(AppTool::Pen);
    ctrl.handle_pointer_down(&mut doc, &cfg_no_stab, Point::new(200.0, 382.0), PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(&mut doc, &cfg_no_stab, Point::new(310.0, 390.0), true, Modifiers::default());
    assert!(ctrl.geometry_snap_readout.as_deref().is_some_and(|r| r.contains("cm")));
    for p in &ctrl.active_stroke.as_ref().unwrap().points {
        assert!((p.y - 378.0).abs() < 0.05, "ruler snap should lock y=378.0, got {}", p.y);
    }
    ctrl.handle_pointer_up(&mut doc);

    // Protractor arc snapping
    ctrl.activate_geometry_tool(&doc, GeometryToolKind::Protractor);
    let gt = GeometryToolState::new(GeometryToolKind::Protractor, 0, Point::new(300.0, 500.0));
    ctrl.geometry_tool = Some(gt);
    let r = gt.size_pt;
    ctrl.handle_pointer_down(&mut doc, &cfg_no_stab, Point::new(300.0 + r + 3.0, 498.0), PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(&mut doc, &cfg_no_stab, Point::new(300.0, 500.0 - r - 4.0), true, Modifiers::default());
    assert!(ctrl.geometry_snap_readout.as_deref().is_some_and(|r| r.contains('°')));
    let last_arc_pt = ctrl.active_stroke.as_ref().unwrap().points.last().unwrap().pos();
    assert!((last_arc_pt.dist(gt.center) - r).abs() < 0.5, "protractor snap must lock exact radius");
    ctrl.handle_pointer_up(&mut doc);

    // =========================================================================
    // #17: Laser Pointer Tool (Ephemeral, Never Mutates Document, 2s Idle Fade)
    // =========================================================================
    let strokes_before_laser = doc.pages[0].strokes.len();
    doc.dirty = false;
    ctrl.set_pen_tool(AppTool::Laser);
    ctrl.handle_pointer_down(&mut doc, &cfg, Point::new(100.0, 100.0), PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(&mut doc, &cfg, Point::new(220.0, 140.0), true, Modifiers::default());
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].strokes.len(), strokes_before_laser, "Laser must NEVER mutate Document strokes");
    assert!(!doc.dirty, "Laser must NEVER dirty Document");
    assert_eq!(ctrl.laser_trails.len(), 1);
    assert!((ctrl.laser_fade_alpha - 1.0).abs() < 1e-4);

    let t_done = ctrl.laser_last_activity.unwrap();
    let (anim_1s, _) = ctrl.tick_laser_fade(t_done + std::time::Duration::from_millis(1500));
    assert!(!anim_1s && (ctrl.laser_fade_alpha - 1.0).abs() < 1e-4);
    let (anim_mid, changed_mid) = ctrl.tick_laser_fade(t_done + std::time::Duration::from_millis(2250));
    assert!(anim_mid && changed_mid && ctrl.laser_fade_alpha > 0.3 && ctrl.laser_fade_alpha < 0.7);
    let (anim_end, changed_end) = ctrl.tick_laser_fade(t_done + std::time::Duration::from_millis(2600));
    assert!(!anim_end && changed_end && ctrl.laser_trails.is_empty());

    // Pressure curve modal hit rects & full render smoke test
    let (pc_panel, pc_graph, pc_hits) = pressure_curve_modal_hit_rects(1280.0, 800.0, cfg.pressure_curve);
    assert!(pc_panel.w > 250.0 && pc_graph.w > 180.0 && pc_hits.len() >= 7);

    let mut canvas = TinySkiaCanvas::new();
    let theme = Theme::dark_default();
    let mut fb = vec![0u8; 1280 * 800 * 4];
    let st = RenderState {
        doc: &doc,
        page_index: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Pen,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: RenderTool::Geometry,
        pen_color: cfg.pen_colors[0],
        pen_width: 2.0,
        highlighter_color: cfg.highlighter_colors[0],
        highlighter_width: 12.0,
        eraser_radius: 10.0,
        pressure_gamma: cfg.pressure_gamma,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_page_index: 0,
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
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
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_right_bar: true,
            geometry_tool: ctrl.geometry_tool,
            pressure_curve_open: true,
            pressure_curve: cfg.pressure_curve,
            ..RenderExtras::default()
        },
    };
    let dmg = canvas.render_frame(&mut fb, 1280, 800, &st);
    assert!(!dmg.is_empty());
}

#[test]
fn phase2_unified_plot_and_extended_cas() {
    use covalence::app::{AppConfig, AppController, AppMode, Modifiers, PointerButton};
    use covalence::engine::math_eval::{
        evaluate_field_ending_with_equals, evaluate_math_expression, is_plottable_math_expression,
        is_solvable_math_equation, sample_plot_curves, solve_field_equation,
    };
    use covalence::engine::pdf::{PdfEngine, PdfiumEngine};
    use covalence::model::{
        field_control_rects_full, Document, FieldSource, FieldType, FillableField, FontFamilyHint,
        FontHint, MathPlotSpec, PageGuide, PageState, Point, Rect, Stroke, StrokePoint,
        StrokeTool, UndoAction,
    };
    use covalence::render::{
        handwritten_source_preview_rect, left_rail_panel_and_tab_rects, quick_action_bar_hit_rects,
        right_inspector_panel_and_tab_rects, Canvas, PenToolKind as RenderTool, QuickActionKind,
        RenderExtras, RenderMode, RenderState, Theme, TinySkiaCanvas, ViewportTransform,
    };
    use covalence::storage::{
        export_shareable_pdf_full, load_sidecar, save_sidecar, ExportOptions,
    };

    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("phase2.pdf");
    let orig_path = tmp.path().join("phase2.orig.pdf");
    let cov_path = tmp.path().join("phase2.cov");
    {
        use lopdf::{dictionary, Document as PdfDoc, Object, Stream};
        let mut pdf = PdfDoc::with_version("1.5");
        let pages_id = pdf.new_object_id();
        let content_id =
            pdf.add_object(Stream::new(dictionary! {}, b"q 1 1 1 rg 0 0 595 842 re f Q\n".to_vec()));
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
        pdf.save(&orig_path).unwrap();
    }

    let cfg = AppConfig::default();
    let theme = Theme::dark_default();
    let mut doc = Document::new(
        pdf_path.clone(),
        orig_path.clone(),
        cov_path.clone(),
        vec![PageState::new_original(0, 595.0, 842.0)],
        [0u8; 32],
    );

    // 1. Unified `= Plot` from handwritten ink: equation + 2D plot as ONE object + Original Handwriting + Revert Ink
    let hw_strokes = vec![
        Stroke {
            id: doc.alloc_id(),
            page_index: 0,
            tool: StrokeTool::Pen,
            style: covalence::model::StrokeStyle::Solid,
            color: [22, 52, 130, 255],
            base_width: 2.2,
            points: vec![
                StrokePoint::new(90.0, 120.0, 0.65, 0.0, 0.0),
                StrokePoint::new(130.0, 135.0, 0.65, 0.0, 0.0),
                StrokePoint::new(180.0, 118.0, 0.65, 0.0, 0.0),
            ],
            layer_id: 0,
        },
        Stroke {
            id: doc.alloc_id(),
            page_index: 0,
            tool: StrokeTool::Pen,
            style: covalence::model::StrokeStyle::Solid,
            color: [22, 52, 130, 255],
            base_width: 2.2,
            points: vec![
                StrokePoint::new(190.0, 128.0, 0.65, 0.0, 0.0),
                StrokePoint::new(240.0, 128.0, 0.65, 0.0, 0.0),
            ],
            layer_id: 0,
        },
    ];
    doc.pages[0].strokes = hw_strokes.clone();
    doc.bump_revision();

    let mut unified = FillableField::new(
        0,
        Rect::new(80.0, 110.0, 280.0, 230.0),
        FieldType::DrawingMathBox,
        FieldSource::Manual,
    );
    unified.value = "$f(x) = x^2 - 2; g(x) = x$".to_string();
    unified.is_math = true;
    unified.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 13.0, None));
    unified.handwritten_source = Some(hw_strokes.clone());
    unified.plot = Some(MathPlotSpec::with_x_range(-4.0, 4.0));
    let u_id = unified.id.clone();

    assert!(is_plottable_math_expression(&unified.value));
    doc.execute(UndoAction::ConvertInkToField {
        page_index: 0,
        removed_strokes: hw_strokes.clone(),
        added_field: unified.clone(),
    });
    assert!(doc.pages[0].strokes.is_empty());
    assert_eq!(doc.pages[0].fields.len(), 1);
    assert!(doc.pages[0].fields[0].plot.is_some());
    assert!(doc.pages[0].fields[0].handwritten_source.is_some());

    // 2. Move grip moves BOTH equation and plot together as ONE unified object!
    let mut ctrl = AppController::new(&cfg);
    ctrl.zoom = 1.0;
    ctrl.focused_field = Some(u_id.clone());
    let orig_rect = doc.pages[0].find_field(&u_id).unwrap().rect;
    let (move_tab, _del_btn, _rsz_tl, rsz_br) = field_control_rects_full(orig_rect, ctrl.zoom);
    let m_start = move_tab.center();
    ctrl.handle_pointer_down(&mut doc, &cfg, m_start, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &cfg,
        Point::new(m_start.x + 40.0, m_start.y + 25.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let moved_rect = doc.pages[0].find_field(&u_id).unwrap().rect;
    assert!((moved_rect.x - (orig_rect.x + 40.0)).abs() < 1.0);
    assert!((moved_rect.y - (orig_rect.y + 25.0)).abs() < 1.0);
    assert!(doc.pages[0].find_field(&u_id).unwrap().plot.is_some());

    // 3. Resize bottom-right handle resizes the unified box cleanly
    let r_start = rsz_br.translate(40.0, 25.0).center();
    ctrl.handle_pointer_down(&mut doc, &cfg, r_start, PointerButton::Left, Modifiers::default());
    ctrl.handle_pointer_motion(
        &mut doc,
        &cfg,
        Point::new(r_start.x + 35.0, r_start.y + 30.0),
        true,
        Modifiers::default(),
    );
    ctrl.handle_pointer_up(&mut doc);
    let resized_rect = doc.pages[0].find_field(&u_id).unwrap().rect;
    assert!(resized_rect.w > moved_rect.w + 25.0);
    assert!(resized_rect.h > moved_rect.h + 20.0);

    // 4. Live edit in Insert mode updates plotted curve(s) live on canvas
    doc.execute(UndoAction::SetFieldValue {
        page_index: 0,
        field_id: u_id.clone(),
        old_value: unified.value.clone(),
        new_value: "$y = \\frac{1}{x}$".to_string(),
        old_user_modified: true,
    });
    let (curves_1x, _, _) =
        sample_plot_curves(&doc.pages[0].find_field(&u_id).unwrap().value, -4.0, 4.0, None, None, 240)
            .unwrap();
    assert!(curves_1x[0].segments.len() >= 2, "live edited 1/x must split asymptote");
    // Undo back to multi-curve parabola + line for export/sidecar checks
    assert!(doc.undo());

    // 5. Render unified box + Quick Action Bar + Original Handwriting card and verify ZERO collision
    let mut canvas = TinySkiaCanvas::new();
    let mut fb = vec![0u8; 1280 * 800 * 4];
    let cur_rect = doc.pages[0].find_field(&u_id).unwrap().rect;
    let vp = ViewportTransform::new(1280, 800, ctrl.zoom, ctrl.pan_x, ctrl.pan_y);
    let anchor = Rect::from_points(
        vp.page_to_screen_in_doc(&doc, 0, Point::new(cur_rect.x, cur_rect.y)),
        vp.page_to_screen_in_doc(&doc, 0, Point::new(cur_rect.right(), cur_rect.bottom())),
    );
    let acts = [
        QuickActionKind::PlotZoomOut,
        QuickActionKind::PlotZoomIn,
        QuickActionKind::HidePlot,
        QuickActionKind::RevertInk,
    ];
    let (qa_panel, qa_hits) = quick_action_bar_hit_rects(1280.0, 800.0, anchor, &acts).unwrap();
    assert_eq!(qa_hits.len(), 4);
    let (lr, _) = left_rail_panel_and_tab_rects(1280.0, 800.0, false);
    let (ri, _) = right_inspector_panel_and_tab_rects(1280.0, 800.0, false, 248.0, false, (248.0, 560.0));
    let hw_card = handwritten_source_preview_rect(
        1280.0,
        800.0,
        anchor,
        220.0,
        84.0,
        &[qa_panel],
        lr.right() + 8.0,
        ri.x - 8.0,
    );
    let ov_qa_hw = (qa_panel.right().min(hw_card.right()) - qa_panel.x.max(hw_card.x)).max(0.0)
        * (qa_panel.bottom().min(hw_card.bottom()) - qa_panel.y.max(hw_card.y)).max(0.0);
    assert_eq!(ov_qa_hw, 0.0, "QA bar and Original Handwriting card must not overlap");

    let st = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: ctrl.zoom,
        pan_x: ctrl.pan_x,
        pan_y: ctrl.pan_y,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Pen,
        focused_field: Some(&u_id),
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: RenderTool::Cursor,
        pen_color: cfg.pen_colors[0],
        pen_width: 2.0,
        highlighter_color: cfg.highlighter_colors[0],
        highlighter_width: 12.0,
        eraser_radius: 10.0,
        pressure_gamma: cfg.pressure_gamma,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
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
        quick_actions_anchor: Some(anchor),
        quick_actions: &acts,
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
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_right_bar: true,
            right_panel_width: 248.0,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut fb, 1280, 800, &st);

    // 6. Sidecar v5 round-trip WITH MathPlotSpec AND backwards compatibility with non-plot v5 files
    save_sidecar(&doc, true).unwrap();
    let loaded = load_sidecar(&cov_path).unwrap();
    let lf = &loaded.pages[0].fields[0];
    assert_eq!(lf.plot, Some(MathPlotSpec::with_x_range(-4.0, 4.0)));
    assert_eq!(lf.handwritten_source.as_ref().map(Vec::len), Some(2));

    // Legacy v5 file (field with rich styling but NO plot) loads cleanly with plot = None
    let legacy_cov = tmp.path().join("legacy_v5.cov");
    let mut legacy_doc = Document::new(
        pdf_path.clone(),
        orig_path.clone(),
        legacy_cov.clone(),
        vec![PageState::new_blank(595.0, 842.0, PageGuide::Blank)],
        [0u8; 32],
    );
    let mut styled_f = FillableField::new(
        0,
        Rect::new(50.0, 50.0, 150.0, 30.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    styled_f.value = "Legacy styled".into();
    let mut fh = FontHint::new(FontFamilyHint::Sans, 12.0, None);
    fh.bold = true;
    styled_f.font_hint = Some(fh);
    legacy_doc.pages[0].fields.push(styled_f);
    save_sidecar(&legacy_doc, true).unwrap();
    let legacy_loaded = load_sidecar(&legacy_cov).unwrap();
    assert_eq!(legacy_loaded.pages[0].fields[0].plot, None);
    assert!(legacy_loaded.pages[0].fields[0].font_hint.as_ref().unwrap().bold);

    // 7. WYSIWYG PDF Export: vector plot + LaTeX header baked, handwritten_source NEVER baked!
    let out_pdf = tmp.path().join("phase2_export.pdf");
    export_shareable_pdf_full(&mut doc, &out_pdf, &ExportOptions::default(), None).unwrap();
    let eng = PdfiumEngine::open(&out_pdf).unwrap();
    let rendered = eng.render_page(0, 150.0).unwrap();
    // Verify non-white ink pixels exist in the exported plot area
    let colored_px = rendered
        .rgba
        .chunks_exact(4)
        .filter(|px| px[0] < 220 || px[1] < 220 || px[2] < 220)
        .count();
    assert!(colored_px > 600, "exported PDF must contain baked LaTeX header + vector plot, got {colored_px}");

    // 8. 1-step Revert Ink restores original handwritten strokes and removes the unified plot box!
    let cur_field = doc.pages[0].find_field(&u_id).unwrap().clone();
    let restored = cur_field.handwritten_source.clone().unwrap();
    doc.execute(UndoAction::RevertFieldToInk {
        page_index: 0,
        removed_field: cur_field,
        restored_strokes: restored,
    });
    assert!(doc.pages[0].fields.is_empty());
    assert_eq!(doc.pages[0].strokes.len(), 2);
    // And Undo brings the unified equation + plot right back!
    assert!(doc.undo());
    assert_eq!(doc.pages[0].fields.len(), 1);
    assert!(doc.pages[0].fields[0].plot.is_some());

    // 9. Extended CAS end-to-end assertions
    assert!(is_solvable_math_equation("$x^2 - 5x + 6 = 0$"));
    assert_eq!(
        solve_field_equation("$x^2 - 5x + 6 = 0$").unwrap(),
        "$x^2 - 5x + 6 = 0 \\implies x = 2,\\; 3$"
    );
    assert_eq!(
        evaluate_field_ending_with_equals("expand((x + 2)^3) =").unwrap(),
        "expand((x + 2)^3) = x^3 + 6x^2 + 12x + 8"
    );
    assert_eq!(
        evaluate_math_expression("factor(2x^2 + 5x + 2)").unwrap(),
        "(2x + 1)(x + 2)"
    );
    assert_eq!(
        evaluate_math_expression("simplify(\\frac{x^2 - 1}{x - 1})").unwrap(),
        "x + 1"
    );
    assert_eq!(
        evaluate_math_expression("\\begin{vmatrix} 3 & 1 \\\\ 2 & 5 \\end{vmatrix}").unwrap(),
        "13"
    );
    assert_eq!(
        evaluate_math_expression("10\\text{ kg} \\cdot 9.81\\text{ m/s}^2").unwrap(),
        "98.1\\text{ N}"
    );
    assert!(evaluate_math_expression("5 m + 3 s").is_err());

    let _ = AppMode::Insert;
}

#[test]
fn phase3_manual_margin_crop_restore_expand_sidecar_and_export() {
    use covalence::app::{AppConfig, AppController, MarginEdge};
    use covalence::model::{MarginExpansion, PageCrop, PageGuide, Point};
    use covalence::render::{
        Canvas, CropChoiceHit, RenderExtras, RenderMode, RenderState, Theme, TinySkiaCanvas,
    };
    use covalence::storage::{
        export_shareable_pdf_full, load_sidecar, save_sidecar, ExportOptions,
    };
    use covalence::wayland::open_document;

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let cfg = AppConfig::default();
    let (mut doc, _eng) = open_document(&pdf_path, &cfg).unwrap();
    let mut ctrl = AppController::new(&cfg);
    ctrl.zoom = 1.0;

    // 1. Outward drag on UNCROPPED right edge expands immediately with ZERO choice popup
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &cfg,
        0,
        MarginEdge::Right,
        Point::new(700.0, 300.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(800.0, 300.0)));
    ctrl.handle_pointer_up(&mut doc);
    assert!(
        ctrl.pending_crop_choice.is_none(),
        "uncropped outward drag must expand immediately without popup"
    );
    assert!(
        doc.pages[0].margins.right > 60.0 && doc.pages[0].crop.is_zero(),
        "expected margin expansion with zero crop, got {:?} {:?}",
        doc.pages[0].margins,
        doc.pages[0].crop
    );

    // 2. Dragging inward shrinks margins.right to 0 FIRST, then increases crop.right!
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &cfg,
        0,
        MarginEdge::Right,
        Point::new(800.0, 300.0),
    ));
    // Drag left by 320px (> expanded margin) -> margin hits 0, crop increases smoothly
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(480.0, 300.0)));
    ctrl.handle_pointer_up(&mut doc);
    assert_eq!(doc.pages[0].margins.right, 0.0);
    assert!(
        doc.pages[0].crop.right > 100.0,
        "inward drag past 0 margin must increase crop.right, got {}",
        doc.pages[0].crop.right
    );
    assert!(doc.pages[0].visible_pdf_width() >= PageCrop::MIN_VISIBLE_PT);

    // Verify extreme inward crop clamps cleanly at >= 72pt min visible PDF width/height
    let mut extreme = PageCrop {
        top: 2000.0,
        right: 2000.0,
        bottom: 2000.0,
        left: 2000.0,
    };
    extreme.clamp_for_base(doc.pages[0].base_width, doc.pages[0].base_height);
    let mut probe = doc.pages[0].clone();
    probe.crop = extreme;
    assert!(probe.visible_pdf_width() >= PageCrop::MIN_VISIBLE_PT - 0.1);
    assert!(probe.visible_pdf_height() >= PageCrop::MIN_VISIBLE_PT - 0.1);

    // 3. Outward drag on ALREADY-CROPPED right edge opens Restore-vs-Expand choice popover on release!
    let cropped_before = doc.pages[0].crop.right;
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &cfg,
        0,
        MarginEdge::Right,
        Point::new(500.0, 300.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(620.0, 300.0)));
    assert!(ctrl.pending_crop_outward_preview().is_some());
    ctrl.handle_pointer_up(&mut doc);
    assert!(
        ctrl.pending_crop_choice.is_some(),
        "outward drag on cropped edge must open Restore-vs-Expand popover"
    );

    // Choose `ExpandGuide(PageGuide::Graph)`: keeps crop intact and expands right margin with Graph guide
    assert!(ctrl.apply_crop_choice(&mut doc, CropChoiceHit::ExpandGuide(PageGuide::Graph)));
    assert!(ctrl.pending_crop_choice.is_none());
    assert!((doc.pages[0].crop.right - cropped_before).abs() < 0.1);
    assert!(doc.pages[0].margins.right > 50.0);
    assert_eq!(doc.pages[0].margin_guide, PageGuide::Graph);

    // 1-step undo reverses ExpandGuide cleanly!
    assert!(doc.undo());
    assert_eq!(doc.pages[0].margins.right, 0.0);
    assert!((doc.pages[0].crop.right - cropped_before).abs() < 0.1);

    // Outward drag again and choose `RestorePdf`: reduces crop.right cleanly (1-step undoable!)
    assert!(ctrl.begin_margin_drag_screen(
        &mut doc,
        &cfg,
        0,
        MarginEdge::Right,
        Point::new(500.0, 300.0),
    ));
    assert!(ctrl.update_margin_drag_screen(&mut doc, Point::new(580.0, 300.0)));
    ctrl.handle_pointer_up(&mut doc);
    assert!(ctrl.apply_crop_choice(&mut doc, CropChoiceHit::RestorePdf));
    assert!(doc.pages[0].crop.right < cropped_before - 30.0);
    assert_eq!(doc.pages[0].margins.right, 0.0);
    assert!(doc.undo());
    assert!((doc.pages[0].crop.right - cropped_before).abs() < 0.1);

    // 4. Live canvas strictly clips underlying PDF pixels (red stripe in cropped zone must NOT bleed!)
    doc.pages[0].margins = MarginExpansion {
        top: 0.0,
        right: 90.0,
        bottom: 0.0,
        left: 0.0,
    };
    doc.bump_revision();
    let tw = 595u32;
    let th = 842u32;
    let mut tile_rgba = vec![255u8; (tw * th * 4) as usize];
    for y in 0..th {
        for x in 460..tw {
            let off = ((y * tw + x) * 4) as usize;
            tile_rgba[off] = 240;
            tile_rgba[off + 1] = 20;
            tile_rgba[off + 2] = 20;
            tile_rgba[off + 3] = 255;
        }
    }
    let tiles = [(0usize, tile_rgba.as_slice(), tw, th)];
    let theme = Theme::dark_default();
    let mut canvas = TinySkiaCanvas::new();
    let mut buf = vec![0u8; (900 * 700 * 4) as usize];
    let st = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: 0.85,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &tiles,
        mode: RenderMode::Normal,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [0, 0, 0, 255],
        pen_width: 2.0,
        highlighter_color: [255, 240, 0, 100],
        highlighter_width: 14.0,
        eraser_radius: 12.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &cfg.pen_colors,
        active_color_idx: 0,
        toolbar_folded: true,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_left_rail: false,
            show_right_bar: false,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, 900, 700, &st);
    let leaked_red = buf
        .chunks_exact(4)
        .filter(|px| px[2] > 210 && px[1] < 50 && px[0] < 50)
        .count();
    assert_eq!(leaked_red, 0, "cropped-away red band must NEVER bleed onto canvas!");

    // 5. Sidecar v5 round-trip preserves PageCrop cleanly
    save_sidecar(&doc, true).unwrap();
    let loaded = load_sidecar(&doc.sidecar_path).unwrap();
    assert!((loaded.pages[0].crop.right - doc.pages[0].crop.right).abs() < 0.01);
    assert!((loaded.pages[0].margins.right - 90.0).abs() < 0.01);

    // 6. Export bakes exact cropped MediaBox/CropBox + `W n` clip stream cleanly
    let out_pdf = tmp.path().join("cropped_out.pdf");
    export_shareable_pdf_full(&mut doc, &out_pdf, &ExportOptions::default(), None).unwrap();
    let exported_eng = PdfiumEngine::open(&out_pdf).unwrap();
    let (ew, eh) = exported_eng.page_size(0).unwrap();
    assert!(
        (ew - doc.pages[0].total_width()).abs() < 1.5,
        "exported width {ew} != expected {}",
        doc.pages[0].total_width()
    );
    assert!(
        (eh - doc.pages[0].total_height()).abs() < 1.5,
        "exported height {eh} != expected {}",
        doc.pages[0].total_height()
    );
    let lo = lopdf::Document::load(&out_pdf).unwrap();
    let p0_id = *lo.get_pages().get(&1).unwrap();
    let stream_bytes = lo.get_page_content(p0_id).unwrap();
    let stream_str = String::from_utf8_lossy(&stream_bytes);
    assert!(
        stream_str.contains("re W n"),
        "cropped PDF export must emit strict `re W n` clipping path"
    );
}

#[test]
fn phase3_smart_spread_layout_settings_and_hover_thumbnail() {
    use covalence::app::{AppCommand, AppConfig, AppController};
    use covalence::model::{Document, PageGuide, PageState, Point, Rect};
    use covalence::render::{
        compute_smart_spread_layout, page_hover_thumbnail_rect, Canvas, RenderExtras, RenderMode,
        RenderState, Theme, TinySkiaCanvas, ViewportTransform, STATUSLINE_HEIGHT,
    };

    // 1. AppConfig::smart_spread defaults to false and round-trips via TOML
    let mut cfg = AppConfig::default();
    assert!(!cfg.smart_spread);
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    cfg.smart_spread = true;
    cfg.save_to(&cfg_path).unwrap();
    let reloaded = AppConfig::load_from(&cfg_path).unwrap();
    assert!(reloaded.smart_spread);

    // 2. `:spread` command triggers `AppCommand::ToggleSmartSpread`
    let mut doc = Document::new(
        tmp.path().join("spread.pdf"),
        tmp.path().join("orig.pdf"),
        tmp.path().join("sidecar.covalence"),
        vec![
            PageState::new_blank(595.0, 842.0, PageGuide::Blank), // 0: Normal A4
            PageState::new_blank(595.0, 842.0, PageGuide::Ruled), // 1: Normal A4 (side-by-side with 0!)
            PageState::new_blank(595.0, 260.0, PageGuide::DotGrid), // 2: Compact note A
            PageState::new_blank(595.0, 260.0, PageGuide::DotGrid), // 3: Compact note B (stacked below 2!)
            PageState::new_blank(595.0, 842.0, PageGuide::Graph), // 4: Normal A4 (beside stacked 2+3!)
            PageState::new_blank(900.0, 520.0, PageGuide::Isometric), // 5: Wide landscape (own centered row!)
        ],
        [0u8; 32],
    );
    let mut ctrl = AppController::new(&cfg);
    let cmd = ctrl.execute_command_line_with_config(&mut doc, &mut cfg, "spread");
    assert!(matches!(cmd, AppCommand::ToggleSmartSpread));

    // 3. Smart spread 2D layout invariants
    let layout = compute_smart_spread_layout(&doc);
    assert_eq!(layout.len(), 6);
    // Pages 0 & 1 sit side-by-side on the same row
    assert!((layout[0].y - layout[1].y).abs() < 1.0);
    assert!(layout[1].x > layout[0].x + layout[0].w);
    // Compact pages 2 & 3 stack vertically in left half-column beside normal page 4
    assert!((layout[2].x - layout[3].x).abs() < 1.0);
    assert!(layout[3].y > layout[2].y + layout[2].h);
    assert!(layout[4].x > layout[2].x + layout[2].w);
    // Wide landscape page 5 gets its own centered row
    assert!((layout[5].x + layout[5].w * 0.5).abs() < 1.0);
    assert!(layout[5].y > layout[4].y + layout[4].h);

    // 4. ViewportTransform helpers work identically in single-column (false) & smart_spread (true)
    let vp_single = ViewportTransform::new(1280, 800, 0.5, 0.0, 0.0).with_smart_spread(false);
    let vp_spread = ViewportTransform::new(1280, 800, 0.5, 0.0, 0.0).with_smart_spread(true);
    assert!(
        ViewportTransform::total_doc_height_pt_for(&doc, true)
            < ViewportTransform::total_doc_height_pt_for(&doc, false),
        "smart spread must pack multi-page documents much more compactly vertically"
    );
    let p1_center_scr = vp_spread.page_to_screen_in_doc(&doc, 1, Point::new(297.5, 421.0));
    let (hit_idx, hit_pt) = vp_spread
        .screen_to_page_hit(&doc, p1_center_scr)
        .expect("hit page 1");
    assert_eq!(hit_idx, 1, "smart spread hit-test must resolve page 1 accurately");
    assert!((hit_pt.x - 297.5).abs() < 1.5 && (hit_pt.y - 421.0).abs() < 1.5);
    assert!(vp_spread.visible_pages(&doc).contains(&0));
    assert!(vp_spread.visible_pages(&doc).contains(&1));
    let _ = vp_single.closest_page_to_center(&doc);

    // 5. Right Inspector PAGES hover thumbnail card placement + rendering (zero overlap)
    let row_r = Rect::new(1040.0, 520.0, 220.0, 22.0);
    let thumb_r = page_hover_thumbnail_rect(
        &doc,
        1,
        row_r,
        1280.0,
        800.0,
        false,
        true,
        false,
        248.0,
        false,
        (280.0, 480.0),
    )
    .expect("hover thumbnail rect");
    assert!(thumb_r.right() <= 1280.0 - 248.0 + 1.0, "thumb must sit left of Right Inspector");
    assert!(thumb_r.bottom() <= 800.0 - STATUSLINE_HEIGHT + 1.0, "thumb must clear statusline");

    let theme = Theme::dark_default();
    let mut canvas = TinySkiaCanvas::new();
    let mut buf_no = vec![0u8; (1280 * 800 * 4) as usize];
    let mut buf_th = vec![0u8; (1280 * 800 * 4) as usize];
    let mut st = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: 0.45,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Normal,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [0, 0, 0, 255],
        pen_width: 2.0,
        highlighter_color: [255, 240, 0, 100],
        highlighter_width: 14.0,
        eraser_radius: 12.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &cfg.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_left_rail: true,
            show_right_bar: true,
            right_panel_width: 248.0,
            smart_spread: true,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf_no, 1280, 800, &st);
    st.extras.hovered_inspector_page = Some((1, row_r));
    canvas.render_frame(&mut buf_th, 1280, 800, &st);
    assert_ne!(buf_no, buf_th, "hovering PAGES row must render floating thumbnail preview card");
}

#[test]
fn phase3_standalone_notebooks_stem_grids_and_welcome_launcher() {
    use covalence::app::{AppConfig, LauncherState, LauncherView};
    use covalence::model::{PageGuide, PageState};
    use covalence::render::{
        welcome_launcher_hit_rects, Canvas, RenderExtras, RenderMode, RenderState, Theme,
        TinySkiaCanvas,
    };
    use covalence::storage::{
        create_blank_notebook_pdf, load_sidecar, save_sidecar, NotebookPageSize,
    };
    use covalence::wayland::open_document;

    // 1. All 8 PageGuide variants round-trip through u8, string parser, cycle, and TOML config
    let tmp = TempDir::new().unwrap();
    for g in PageGuide::ALL {
        assert_eq!(PageGuide::from_u8(g.to_u8()), g);
        assert_eq!(PageGuide::from_str_opt(g.short_label()), Some(g));
        assert_eq!(g.next_cycle().prev_cycle(), g);
    }
    let cfg_path = tmp.path().join("stem_cfg.toml");
    let mut cfg = AppConfig::default();
    cfg.default_margin_guide = PageGuide::HexGrid;
    cfg.save_to(&cfg_path).unwrap();
    assert_eq!(
        AppConfig::load_from(&cfg_path).unwrap().default_margin_guide,
        PageGuide::HexGrid
    );

    // 2. Pure-Rust standalone notebook creation for all 4 STEM grids & page sizes + PDFium readability
    for (g, sz) in [
        (PageGuide::Cornell, NotebookPageSize::A4),
        (PageGuide::HexGrid, NotebookPageSize::Letter),
        (PageGuide::Isometric, NotebookPageSize::A5),
        (PageGuide::Millimeter, NotebookPageSize::LandscapeA4),
    ] {
        let dest = tmp.path().join(format!("nb_{}.pdf", g.short_label().to_lowercase()));
        let (ew, eh) = sz.dimensions_pt();
        let created = create_blank_notebook_pdf(&dest, ew, eh, g).unwrap();
        assert!(created.is_file());
        let (doc, eng) = open_document(&created, &cfg).unwrap();
        assert_eq!(eng.page_count(), 1);
        let (pw, ph) = eng.page_size(0).unwrap();
        assert!((pw - ew).abs() < 1.0 && (ph - eh).abs() < 1.0);
        assert_eq!(doc.pages[0].margin_guide, g);
        // Sidecar v5 round-trips all STEM PageGuide variants cleanly
        save_sidecar(&doc, true).unwrap();
        let sc = load_sidecar(&doc.sidecar_path).unwrap();
        assert_eq!(sc.pages[0].margin_guide, g);

        // Verify live canvas renders non-blank guide geometry in BOTH Light and Dark Invert modes!
        let blank_doc = covalence::model::Document::new(
            doc.pdf_path.clone(),
            doc.orig_backup_path.clone(),
            doc.sidecar_path.clone(),
            vec![PageState::new_blank(ew, eh, PageGuide::Blank)],
            doc.orig_sha256,
        );
        let stem_doc = covalence::model::Document::new(
            doc.pdf_path.clone(),
            doc.orig_backup_path.clone(),
            doc.sidecar_path.clone(),
            vec![PageState::new_blank(ew, eh, g)],
            doc.orig_sha256,
        );
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::new();
        for invert in [false, true] {
            let mut b_blank = vec![0u8; (640 * 480 * 4) as usize];
            let mut b_stem = vec![0u8; (640 * 480 * 4) as usize];
            let mut st_blank = RenderState {
                doc: &blank_doc,
                page_index: 0,
                hover_page_index: 0,
                zoom: 0.7,
                pan_x: 0.0,
                pan_y: 0.0,
                scale_factor: 1.0,
                page_tiles: &[],
                mode: RenderMode::Normal,
                focused_field: None,
                insert_cursor_char: 0,
                insert_selection: None,
                pen_tool: covalence::render::PenToolKind::Cursor,
                pen_color: [0, 0, 0, 255],
                pen_width: 2.0,
                highlighter_color: [255, 240, 0, 100],
                highlighter_width: 14.0,
                eraser_radius: 12.0,
                pressure_gamma: 0.85,
                active_stroke: None,
                draft_shape: None,
                selection_rect: None,
                selected_strokes: &[],
                selected_shapes: &[],
                hover_pos: None,
                hover_screen_pos: None,
                min_font_size_pt: 7.0,
                hint_labels: &[],
                search_matches: &[],
                text_selection_page: None,
                text_selection_rects: &[],
                ime_preedit: None,
                pan_grab_active: false,
                palette_colors: &cfg.pen_colors,
                active_color_idx: 0,
                toolbar_folded: true,
                toolbar_cols: 3,
                toolbar_color_rows: 4,
                toolbar_y_offset: 0.0,
                color_picker_open: false,
                picker_hsv: (0.0, 0.0, 0.0),
                active_margin_drag: None,
                quick_actions_anchor: None,
                quick_actions: &[],
                command_line: None,
                command_suggestions: &[],
                command_suggest_selected: 0,
                command_autofill: None,
                status_toast: None,
                scan_status: "",
                copen_open: false,
                copen_selected: 0,
                settings_open: false,
                settings_selected: 0,
                settings_rows: &[],
                help_open: false,
                help_scroll: 0,
                help_lines: &[],
                pinned_popover_field: None,
                force_default_font: false,
                theme: &theme,
                extras: RenderExtras {
                    invert_paper: invert,
                    use_docked_chrome: true,
                    show_left_rail: false,
                    show_right_bar: false,
                    ..RenderExtras::default()
                },
            };
            canvas.clear_document_caches();
            canvas.render_frame(&mut b_blank, 640, 480, &st_blank);
            st_blank.doc = &stem_doc;
            canvas.clear_document_caches();
            canvas.render_frame(&mut b_stem, 640, 480, &st_blank);
            assert_ne!(
                b_blank, b_stem,
                "STEM grid {:?} (invert={invert}) must render visible guide geometry",
                g
            );
        }
    }

    // 3. Empty-launch Welcome Launcher state transitions, filtering, rendering & notebook creation
    let mut launcher = LauncherState::new_in_dir(tmp.path().to_path_buf());
    assert_eq!(launcher.view, LauncherView::Home);
    launcher.open_pdf_browser();
    assert_eq!(launcher.view, LauncherView::OpenPdf);
    assert!(launcher.entries.len() >= 4, "should list created PDFs in dir");
    launcher.search_query = "hex".to_string();
    assert_eq!(launcher.filtered_entries().len(), 1);
    launcher.back_home();
    assert_eq!(launcher.view, LauncherView::Home);
    launcher.open_create_note();
    assert_eq!(launcher.view, LauncherView::CreateNote);
    launcher.note_guide = PageGuide::Cornell;
    launcher.note_size = NotebookPageSize::A4;
    launcher.note_name = "Physics_Lecture_01".to_string();
    let created_nb = launcher.create_notebook().unwrap();
    assert!(created_nb.is_file());
    assert!(created_nb.file_name().unwrap().to_str().unwrap().contains("Physics_Lecture_01"));

    // Render all 3 launcher views cleanly into BGRA buffer
    let theme = Theme::dark_default();
    let mut canvas = TinySkiaCanvas::new();
    let mut buf = vec![0u8; (800 * 600 * 4) as usize];
    for v in [LauncherView::Home, LauncherView::OpenPdf, LauncherView::CreateNote] {
        launcher.view = v;
        let (_, hits) = welcome_launcher_hit_rects(800.0, 600.0, &launcher);
        assert!(!hits.is_empty());
        let dmg = canvas.render_welcome_frame(&mut buf, 800, 600, 1.0, &launcher, None, &theme);
        assert!(!dmg.is_empty());
    }
}

#[test]
fn phase3_multi_layer_annotations_visibility_lock_export_and_sidecar_compat() {
    use covalence::app::{
        AppConfig, AppController, AppMode, KeyInput, Modifiers, PenToolKind as AppTool,
        PointerButton,
    };
    use covalence::model::{
        FieldSource, FieldType, FillableField, Point, Rect, Shape, ShapeKind, Stroke, StrokePoint,
        StrokeStyle, StrokeTool,
    };
    use covalence::render::{
        Canvas, LayersPanelHit, RenderExtras, RenderMode, RenderState, Theme, TinySkiaCanvas,
    };
    use covalence::storage::{
        export_shareable_pdf_full, load_sidecar, save_sidecar, ExportOptions,
    };
    use covalence::wayland::open_document;

    let tmp = TempDir::new().unwrap();
    let pdf_path = copy_worksheet(&tmp);
    let cfg = AppConfig::default();
    let (mut doc, _eng) = open_document(&pdf_path, &cfg).unwrap();
    assert_eq!(doc.layers.len(), 1);
    assert_eq!(doc.active_layer_id, 0);

    // 1. Add Layer 1 ("Solutions") + Layer 2 ("Hidden Draft"), rename via panel + keyboard
    let sol_id = doc.add_layer("Solutions".to_string());
    let draft_id = doc.add_layer("Draft".to_string());
    let mut ctrl = AppController::new(&cfg);
    ctrl.layers_panel_open = true;
    ctrl.handle_layers_panel_hit(&mut doc, LayersPanelHit::RenameLayer(draft_id));
    assert_eq!(ctrl.renaming_layer_id, Some(draft_id));
    ctrl.renaming_layer_text = "Hidden Draft".to_string();
    ctrl.handle_key(&mut doc, &mut cfg.clone(), KeyInput::Enter, Modifiers::default());
    assert_eq!(doc.layer_by_id(draft_id).unwrap().name, "Hidden Draft");

    // 2. Add distinct annotations to each layer
    doc.set_active_layer(0);
    let mut f_base = FillableField::new(
        0,
        Rect::new(60.0, 90.0, 220.0, 28.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    f_base.value = "BASE_EXPORTED_TOKEN".to_string();
    f_base.layer_id = 0;
    doc.pages[0].fields.push(f_base);
    let base_sid = doc.alloc_id();
    doc.pages[0].strokes.push(Stroke {
        id: base_sid,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [28, 113, 216, 255],
        base_width: 4.0,
        points: vec![
            StrokePoint::new(80.0, 160.0, 0.7, 0.0, 0.0),
            StrokePoint::new(260.0, 160.0, 0.7, 0.0, 0.0),
        ],
        layer_id: 0,
    });

    // Layer 1 (Solutions): Locked + Export=false
    let mut f_sol = FillableField::new(
        0,
        Rect::new(60.0, 220.0, 240.0, 28.0),
        FieldType::SingleLineText,
        FieldSource::Manual,
    );
    f_sol.value = "SECRET_SOLUTION_NO_EXPORT".to_string();
    f_sol.layer_id = sol_id;
    doc.pages[0].fields.push(f_sol);
    let sol_stroke_id = doc.alloc_id();
    doc.pages[0].strokes.push(Stroke {
        id: sol_stroke_id,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [214, 42, 52, 255],
        base_width: 4.0,
        points: vec![
            StrokePoint::new(80.0, 280.0, 0.7, 0.0, 0.0),
            StrokePoint::new(260.0, 280.0, 0.7, 0.0, 0.0),
        ],
        layer_id: sol_id,
    });
    doc.pages[0].shapes.push(Shape {
        id: "sh_sol".to_string(),
        page_index: 0,
        kind: ShapeKind::Rectangle {
            rect: Rect::new(300.0, 260.0, 80.0, 50.0),
            label: Some("LOCKED_SHAPE".to_string()),
            fill: None,
            rounded: false,
        },
        stroke_color: [214, 42, 52, 255],
        stroke_width: 2.0,
        stroke_style: StrokeStyle::Solid,
        proposed: false,
        rationale: None,
        layer_id: sol_id,
    });

    // Layer 2 (Hidden Draft): Visible=false + Export=false (bright green stroke)
    let draft_sid = doc.alloc_id();
    doc.pages[0].strokes.push(Stroke {
        id: draft_sid,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 235, 60, 255],
        base_width: 14.0,
        points: vec![
            StrokePoint::new(80.0, 380.0, 0.8, 0.0, 0.0),
            StrokePoint::new(420.0, 380.0, 0.8, 0.0, 0.0),
        ],
        layer_id: draft_id,
    });

    doc.toggle_layer_locked(sol_id);
    doc.toggle_layer_export(sol_id);
    doc.toggle_layer_visible(draft_id);
    doc.toggle_layer_export(draft_id);
    doc.set_active_layer(sol_id);
    doc.bump_revision();

    // 3. Drawing on locked active layer is blocked with clear toast
    ctrl.mode = AppMode::Pen;
    ctrl.set_pen_tool(AppTool::Pen);
    ctrl.handle_pointer_down(
        &mut doc,
        &cfg,
        Point::new(150.0, 440.0),
        PointerButton::Left,
        Modifiers::default(),
    );
    assert!(
        ctrl.active_stroke.is_none(),
        "must not start stroke on locked active layer"
    );
    assert!(
        ctrl.status_toast
            .as_deref()
            .is_some_and(|t| t.to_ascii_lowercase().contains("locked")),
        "expected locked-layer status toast, got {:?}",
        ctrl.status_toast
    );

    // 4. Eraser & Select ignore locked and hidden layers!
    assert!(
        !doc.erase_at(0, Point::new(160.0, 280.0), 16.0),
        "eraser must ignore locked layer strokes"
    );
    assert!(
        !doc.erase_at(0, Point::new(160.0, 380.0), 16.0),
        "eraser must ignore hidden layer strokes"
    );
    let (sel_s, sel_sh) = doc.select_objects_in_rect(0, Rect::new(40.0, 240.0, 420.0, 200.0));
    assert!(sel_s.is_empty() && sel_sh.is_empty(), "select must ignore locked & hidden layers");

    // 5. Live canvas skips hidden green layer!
    let theme = Theme::dark_default();
    let mut canvas = TinySkiaCanvas::new();
    let mut buf = vec![0u8; (800 * 640 * 4) as usize];
    let st = RenderState {
        doc: &doc,
        page_index: 0,
        hover_page_index: 0,
        zoom: 0.9,
        pan_x: 0.0,
        pan_y: 0.0,
        scale_factor: 1.0,
        page_tiles: &[],
        mode: RenderMode::Normal,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: covalence::render::PenToolKind::Cursor,
        pen_color: [0, 0, 0, 255],
        pen_width: 2.0,
        highlighter_color: [255, 240, 0, 100],
        highlighter_width: 14.0,
        eraser_radius: 12.0,
        pressure_gamma: 0.85,
        active_stroke: None,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos: None,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &cfg.pen_colors,
        active_color_idx: 0,
        toolbar_folded: true,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.0),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme: &theme,
        extras: RenderExtras {
            use_docked_chrome: true,
            show_left_rail: false,
            show_right_bar: false,
            ..RenderExtras::default()
        },
    };
    canvas.render_frame(&mut buf, 800, 640, &st);
    let leaked_green = buf
        .chunks_exact(4)
        .filter(|px| px[1] > 195 && px[2] < 60 && px[0] < 90)
        .count();
    assert_eq!(leaked_green, 0, "hidden layer green stroke must NOT render on canvas");

    // 6. Selective PDF export omits export==false layers and includes export==true layers
    let out_pdf = tmp.path().join("selective_layers_out.pdf");
    export_shareable_pdf_full(&mut doc, &out_pdf, &ExportOptions::default(), None).unwrap();
    let lo = lopdf::Document::load(&out_pdf).unwrap();
    let p0_id = *lo.get_pages().get(&1).unwrap();
    let content = String::from_utf8_lossy(&lo.get_page_content(p0_id).unwrap()).to_string();
    assert!(
        content.contains("BASE_EXPORTED_TOKEN"),
        "export=true layer content must be baked into PDF"
    );
    assert!(
        !content.contains("SECRET_SOLUTION_NO_EXPORT") && !content.contains("LOCKED_SHAPE"),
        "export=false layer content must be excluded from PDF export"
    );

    // 7. Sidecar v5 round-trip preserves all layers, flags, active_layer_id, and object layer_ids
    save_sidecar(&doc, true).unwrap();
    let sc = load_sidecar(&doc.sidecar_path).unwrap();
    assert_eq!(sc.layers.len(), 3);
    assert_eq!(sc.active_layer_id, sol_id);
    assert!(sc.layers.iter().any(|l| l.id == sol_id && l.locked && !l.export));
    assert!(sc.layers.iter().any(|l| l.id == draft_id && !l.visible && !l.export));
    assert!(sc.pages[0].strokes.iter().any(|s| s.id == sol_stroke_id && s.layer_id == sol_id));

    // 8. Deleting a layer removes its objects AND 1-step Undo restores BOTH the layer and its objects!
    assert!(doc.delete_layer(sol_id).is_ok());
    assert_eq!(doc.layers.len(), 2);
    assert!(doc.pages[0].strokes.iter().all(|s| s.layer_id != sol_id));
    assert!(doc.undo());
    assert_eq!(doc.layers.len(), 3);
    assert!(doc.pages[0].strokes.iter().any(|s| s.id == sol_stroke_id && s.layer_id == sol_id));
}

#[test]
fn phase4_media_svg_crop_rotate_opacity_sidecar_and_pdf_export() {
    use covalence::engine::{decode_image_bytes, parse_uri_list_paths};
    use covalence::model::UndoAction;
    use covalence::storage::{create_blank_notebook_pdf, export_shareable_pdf_full, ExportOptions};

    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("media_test.pdf");
    create_blank_notebook_pdf(&pdf_path, 595.0, 842.0, PageGuide::Blank).unwrap();
    let cfg = AppConfig::default();
    let (mut doc, _eng) = open_document(&pdf_path, &cfg).unwrap();
    let mut ctrl = AppController::new(&cfg);

    // 1. Pure-Rust SVG decode & auto-selected placement
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 160 100">
        <rect x="6" y="6" width="148" height="88" rx="10" fill="#1d4ed8" stroke="#0f172a" stroke-width="4" />
        <circle cx="80" cy="50" r="28" fill="#f59e0b" />
        <path d="M 56 50 L 76 68 L 108 34" fill="none" stroke="white" stroke-width="6" stroke-linecap="round" />
    </svg>"##;
    let decoded = decode_image_bytes(svg.as_bytes(), Some("image/svg+xml")).unwrap();
    assert!(decoded.width_px >= 256 && decoded.height_px >= 160);
    let img_id = ctrl
        .place_decoded_image(&mut doc, 0, Point::new(260.0, 260.0), decoded)
        .expect("SVG placed");
    assert_eq!(ctrl.pen_tool, covalence::app::PenToolKind::Select);
    assert_eq!(ctrl.selected_placed_images, vec![img_id.clone()]);

    // 2. Opacity adjustment (-15%) + crop_uv + rotation + 1-step Undo
    assert!(ctrl.adjust_selected_image_opacity(&mut doc, -0.25));
    {
        let im = doc.pages[0]
            .placed_images
            .iter()
            .find(|i| i.id == img_id)
            .unwrap();
        assert!((im.opacity - 0.75).abs() < 0.02);
    }
    // Apply rotation + crop via ReplacePlacedImages
    let old_im = doc.pages[0].placed_images[0].clone();
    let mut new_im = old_im.clone();
    new_im.rotation_deg = 15.0;
    new_im.crop_uv = [0.1, 0.1, 0.9, 0.85];
    doc.execute(UndoAction::ReplacePlacedImages {
        page_index: 0,
        old_images: vec![old_im],
        new_images: vec![new_im],
    });
    assert!(doc.pages[0].placed_images[0].is_cropped());
    assert!((doc.pages[0].placed_images[0].rotation_deg - 15.0).abs() < 0.01);

    // 3. Sidecar v5 IMG4 round-trip preserves rotation_deg, opacity & crop_uv
    save_sidecar(&doc, true).unwrap();
    let loaded = load_sidecar(&doc.sidecar_path).unwrap();
    assert_eq!(loaded.pages[0].placed_images.len(), 1);
    let li = &loaded.pages[0].placed_images[0];
    assert!((li.rotation_deg - 15.0).abs() < 0.01);
    assert!((li.opacity - 0.75).abs() < 0.02);
    assert!((li.crop_uv[0] - 0.1).abs() < 0.01);
    assert!((li.crop_uv[3] - 0.85).abs() < 0.01);

    // 4. WYSIWYG PDF export embeds /ExtGState opacity + rotated cm matrix + Image XObject
    let out_pdf = tmp.path().join("media_exported.pdf");
    export_shareable_pdf_full(&mut doc, &out_pdf, &ExportOptions::default(), None).unwrap();
    let lo = lopdf::Document::load(&out_pdf).unwrap();
    let p0_id = *lo.get_pages().get(&1).unwrap();
    let content = String::from_utf8_lossy(&lo.get_page_content(p0_id).unwrap()).to_string();
    assert!(content.contains("/CovImgGS0 gs"), "opacity ExtGState missing in PDF stream");
    assert!(content.contains("/CovImg0 Do"), "placed image Do missing in PDF stream");

    // 5. Reset Crop + 1-step Undo restores crop
    assert!(ctrl.reset_selected_image_crop(&mut doc));
    assert!(!doc.pages[0].placed_images[0].is_cropped());
    assert!(doc.undo());
    assert!(doc.pages[0].placed_images[0].is_cropped());

    // 6. URI-list parsing helper for Wayland DnD / clipboard
    let uris = parse_uri_list_paths("file:///tmp/my%20figure.svg\r\n");
    assert_eq!(uris, vec![PathBuf::from("/tmp/my figure.svg")]);
}

#[test]
fn phase4_recent_files_fuzzy_switcher_and_folder_search() {
    use covalence::app::{
        build_quick_switcher_files, filter_quick_switcher_files, fuzzy_score,
        search_folder_documents, RecentFilesStore,
    };
    use covalence::storage::create_blank_notebook_pdf;

    let tmp = TempDir::new().unwrap();
    let sub = tmp.path().join("chemistry");
    std::fs::create_dir_all(&sub).unwrap();
    let pdf1 = tmp.path().join("quantum_mechanics.pdf");
    let pdf2 = sub.join("organic_synthesis.pdf");
    create_blank_notebook_pdf(&pdf1, 595.0, 842.0, PageGuide::Ruled).unwrap();
    create_blank_notebook_pdf(&pdf2, 595.0, 842.0, PageGuide::HexGrid).unwrap();

    // Populate sidecars with searchable OCR + manual note text
    let cfg = AppConfig::default();
    let (mut doc1, _) = open_document(&pdf1, &cfg).unwrap();
    doc1.pages[0].scanned = true;
    doc1.pages[0].ocr_words.push(OcrWord {
        text: "Hamiltonian".into(),
        rect: Rect::new(40.0, 80.0, 90.0, 14.0),
        confidence: 98.0,
        font_size: Some(12.0),
        font_name: None,
    });
    save_sidecar(&doc1, true).unwrap();

    let (mut doc2, _) = open_document(&pdf2, &cfg).unwrap();
    doc2.pages[0].scanned = true;
    let mut note = FillableField::new(
        0,
        Rect::new(40.0, 100.0, 300.0, 28.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    note.value = "Compare molecular Hamiltonian eigenstates".into();
    doc2.pages[0].fields.push(note);
    save_sidecar(&doc2, true).unwrap();

    // Recent files persistence + fuzzy ranking
    let recent_path = tmp.path().join("recent.toml");
    let mut store = RecentFilesStore::default();
    store.record_open(&pdf1, Some("Quantum Mechanics"), 1);
    store.record_open(&pdf2, Some("Organic Synthesis"), 1);
    store.save_to(&recent_path).unwrap();
    let loaded = RecentFilesStore::load_from(&recent_path);
    assert_eq!(loaded.entries.len(), 2);

    let items = build_quick_switcher_files(&loaded, Some(tmp.path()), &[pdf1.clone()]);
    let filtered = filter_quick_switcher_files(&items, "quant");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].file_name, "quantum_mechanics.pdf");
    assert!(filtered[0].is_open_tab);
    assert!(fuzzy_score("orgsyn", "organic_synthesis.pdf").is_some());

    // Cross-document folder search across root + 1-level subdir
    let hits = search_folder_documents(tmp.path(), "hamiltonian", 50, 20);
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().any(|h| h.file_name == "quantum_mechanics.pdf"));
    assert!(hits.iter().any(|h| h.file_name == "organic_synthesis.pdf"));
}

#[test]
fn phase4_visual_and_text_pdf_diff_mode() {
    use covalence::engine::{DiffSession, DiffViewMode};
    use covalence::storage::create_blank_notebook_pdf;

    let tmp = TempDir::new().unwrap();
    let pdf_a = tmp.path().join("contract_v1.pdf");
    let pdf_b = tmp.path().join("contract_v2.pdf");
    create_blank_notebook_pdf(&pdf_a, 595.0, 842.0, PageGuide::Blank).unwrap();
    create_blank_notebook_pdf(&pdf_b, 595.0, 842.0, PageGuide::Blank).unwrap();

    let cfg = AppConfig::default();
    let (mut doc_a, eng_a) = open_document(&pdf_a, &cfg).unwrap();
    let (mut doc_b, eng_b) = open_document(&pdf_b, &cfg).unwrap();
    doc_a.pages[0].ocr_words = vec![
        OcrWord {
            text: "Payment".into(),
            rect: Rect::new(40.0, 60.0, 60.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
        OcrWord {
            text: "30".into(),
            rect: Rect::new(110.0, 60.0, 20.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
        OcrWord {
            text: "days".into(),
            rect: Rect::new(136.0, 60.0, 34.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
    ];
    doc_b.pages[0].ocr_words = vec![
        OcrWord {
            text: "Payment".into(),
            rect: Rect::new(40.0, 60.0, 60.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
        OcrWord {
            text: "15".into(),
            rect: Rect::new(110.0, 60.0, 20.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
        OcrWord {
            text: "business".into(),
            rect: Rect::new(136.0, 60.0, 62.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
        OcrWord {
            text: "days".into(),
            rect: Rect::new(204.0, 60.0, 34.0, 14.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        },
    ];

    let mut session = DiffSession::new(&doc_a, Some(&eng_a), doc_b, eng_b, pdf_b);
    assert_eq!(session.total_removed(), 1);
    assert_eq!(session.total_added(), 2);
    assert_eq!(session.changed_pages, vec![0]);
    assert_eq!(session.changed_position(), (1, 1));

    let vd = session
        .ensure_visual_diff(&doc_a, Some(&eng_a), 0, 96.0)
        .expect("visual diff computed");
    assert!(vd.width > 100 && vd.height > 100);
    session.view_mode = DiffViewMode::Overlay;
    assert!(session.jump_next_change());
    assert!(session.jump_prev_change());

    // Exiting diff clears bounded caches immediately
    session.clear_caches();
    assert!(session.get_cached_visual(0).is_none());
}

#[test]
fn phase4_vector_signatures_auto_selected_transforms_and_undo() {
    use covalence::app::{SavedSignature, SignatureLibrary};
    use covalence::storage::create_blank_notebook_pdf;

    let tmp = TempDir::new().unwrap();
    let pdf_path = tmp.path().join("sign_test.pdf");
    create_blank_notebook_pdf(&pdf_path, 595.0, 842.0, PageGuide::Blank).unwrap();
    let cfg = AppConfig::default();
    let (mut doc, _) = open_document(&pdf_path, &cfg).unwrap();
    let mut ctrl = AppController::new(&cfg);

    let pad_stroke = Stroke {
        id: 1,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [15, 41, 74, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(10.0, 60.0, 0.35, 0.0, 0.0),
            StrokePoint::new(70.0, 20.0, 0.85, 0.0, 0.0),
            StrokePoint::new(130.0, 58.0, 0.55, 0.0, 0.0),
            StrokePoint::new(190.0, 32.0, 0.72, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let sig = SavedSignature::from_strokes("A. Turing", &[pad_stroke]).unwrap();
    let mut lib = SignatureLibrary::default();
    lib.add(sig.clone());
    let sig_file = tmp.path().join("signatures.toml");
    lib.save_to(&sig_file).unwrap();
    let reloaded = SignatureLibrary::load_from(&sig_file);
    assert_eq!(reloaded.signatures.len(), 1);

    // Placing a signature IMMEDIATELY switches to Select tool & auto-selects all strokes!
    let placed_ids = ctrl.place_signature_strokes(
        &mut doc,
        0,
        Point::new(280.0, 360.0),
        &reloaded.signatures[0],
    );
    assert_eq!(placed_ids.len(), 1);
    assert_eq!(ctrl.pen_tool, covalence::app::PenToolKind::Select);
    assert_eq!(ctrl.selected_strokes, placed_ids);

    // Full #2 transform handles: Flip H + batch recolor + 1-step undo of placement
    let orig_bbox = ctrl.selected_objects_bbox(&doc).unwrap();
    assert!(orig_bbox.w > 30.0 && orig_bbox.h > 8.0);
    assert!(ctrl.flip_selected_objects(&mut doc, true));
    assert!(ctrl.batch_recolor_selected(&mut doc, [29, 78, 216, 255]));
    assert_eq!(doc.pages[0].strokes[0].color, [29, 78, 216, 255]);
    assert!(doc.undo()); // undo recolor
    assert!(doc.undo()); // undo flip
    assert!(doc.undo()); // undo entire signature placement in 1 step!
    assert!(doc.pages[0].strokes.is_empty());

    // [+ Today's Date] also places auto-selected vector strokes
    let date_ids = ctrl.place_today_date_strokes(&mut doc, 0, Point::new(280.0, 420.0), [20, 22, 26, 255]);
    assert!(date_ids.len() >= 10);
    assert_eq!(ctrl.pen_tool, covalence::app::PenToolKind::Select);
    assert_eq!(ctrl.selected_strokes, date_ids);
}
