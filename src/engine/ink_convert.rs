use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform,
};

use crate::engine::ocr::OcrCropSession;
use crate::engine::HybridOcrBackend;
use crate::model::{
    FieldSource, FieldType, FillableField, FontFamilyHint, FontHint, Point, Rect, Stroke,
    StrokeTool,
};

const PSM_SINGLE_BLOCK: i32 = 6;
const PSM_SINGLE_LINE: i32 = 7;
const PSM_SINGLE_WORD: i32 = 8;
const PSM_SINGLE_CHAR: i32 = 10;
const PSM_SPARSE_TEXT: i32 = 11;

const MATH_WHITELIST: &str =
    "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ+-=*/()[]{}.,^_|<>!";

/// Converts selected handwritten `strokes` into a typed `FillableField` (text or LaTeX math)
/// using 100% offline dedicated crop OCR (zero line subtraction, median x-height normalization,
/// slant deskew, crisp non-blobby stroke rendering, dictionary-free math LSTM) and a 2D
/// structural math parser (fractions, square roots, superscripts/subscripts, baseline runs,
/// and geometric operators).
/// Always creates a `FieldSource::Manual` field so all text-box controls (auto-expand, move,
/// corner resize, delete, unfocus) work immediately, and preserves original strokes in
/// `field.handwritten_source` for in-editor preview (never exported to shareable PDFs).
/// Short-lived lazy Tesseract crop session reused across all trial rasterizations & PSMs
/// within a single `convert_strokes_to_field` call. Dropping it immediately frees `TessBaseAPI`
/// so idle RSS stays < 80 MB.
struct LazyCropSession<'a> {
    backend: &'a HybridOcrBackend,
    whitelist: Option<&'static str>,
    session: Option<OcrCropSession>,
    init_attempted: bool,
    gray_buf: Vec<u8>,
}

impl<'a> LazyCropSession<'a> {
    fn new(backend: &'a HybridOcrBackend, whitelist: Option<&'static str>) -> Self {
        Self {
            backend,
            whitelist,
            session: None,
            init_attempted: false,
            gray_buf: Vec::new(),
        }
    }

    /// Converts a black-on-white `Pixmap` into a reusable 1-channel 8-bit grayscale buffer once
    /// per variant (4x less RAM, zero Leptonica `PIX` allocation).
    fn load_pixmap_gray(&mut self, pm: &Pixmap) -> (u32, u32) {
        let w = pm.width();
        let h = pm.height();
        let npix = w as usize * h as usize;
        self.gray_buf.clear();
        self.gray_buf.reserve(npix);
        // Strokes are rendered black (0,0,0,255) on white (255,255,255,255), so R == G == B == lum.
        self.gray_buf
            .extend(pm.data().chunks_exact(4).map(|px| px[0]));
        (w, h)
    }

    fn recognize_loaded(&mut self, width: u32, height: u32, psm: i32) -> (String, f32) {
        if !self.init_attempted {
            self.init_attempted = true;
            self.session = self.backend.open_crop_session(self.whitelist);
        }
        if let Some(sess) = self.session.as_mut() {
            sess.recognize_gray(&self.gray_buf, width, height, psm)
        } else {
            (String::new(), 0.0)
        }
    }
}

pub fn convert_strokes_to_field(
    page_index: usize,
    strokes: &[Stroke],
    ocr_backend: &HybridOcrBackend,
    as_math: bool,
) -> Result<FillableField, String> {
    let pen_strokes: Vec<&Stroke> = strokes
        .iter()
        .filter(|s| s.tool != StrokeTool::Highlighter && !s.points.is_empty())
        .collect();
    if pen_strokes.is_empty() {
        return Err("No pen strokes selected to convert".to_string());
    }
    let b = union_bbox(&pen_strokes).ok_or_else(|| "Selected strokes have no geometry".to_string())?;

    let mut session = LazyCropSession::new(
        ocr_backend,
        if as_math { Some(MATH_WHITELIST) } else { None },
    );
    let cleaned = if as_math {
        let raw_tex = parse_math_lines(&pen_strokes, &mut session);
        normalize_handwritten_to_latex(&raw_tex)
    } else {
        recognize_handwritten_text_lines(&pen_strokes, &mut session)
    };
    drop(session);

    let field_rect = Rect::new(
        b.x,
        b.y,
        b.w.max(96.0),
        b.h.max(if as_math { 38.0 } else { 24.0 }),
    );
    let ftype = if as_math {
        FieldType::DrawingMathBox
    } else if cleaned.contains('\n') || field_rect.h >= 38.0 {
        FieldType::MultiLineText
    } else {
        FieldType::SingleLineText
    };
    let mut field = FillableField::new(page_index, field_rect, ftype, FieldSource::Manual);
    field.font_hint = Some(FontHint::new(FontFamilyHint::Sans, 11.5, None));
    field.value = cleaned;
    field.is_math = as_math;
    field.handwritten_source = Some(strokes.to_vec());
    field.user_modified = true;
    Ok(field)
}

fn union_bbox(strokes: &[&Stroke]) -> Option<Rect> {
    let mut acc: Option<Rect> = None;
    for s in strokes {
        if let Some(r) = stroke_bbox(s) {
            acc = Some(match acc {
                Some(a) => a.union(&r),
                None => r,
            });
        }
    }
    acc
}

fn stroke_bbox(s: &Stroke) -> Option<Rect> {
    if s.points.is_empty() {
        return None;
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for p in &s.points {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    let pad = (s.base_width * 0.5).max(1.0);
    Some(Rect::from_ltrb(
        min_x - pad,
        min_y - pad,
        max_x + pad,
        max_y + pad,
    ))
}

/// Estimates handwriting slant (`tan(angle)`, positive = leaning right like italic) from
/// near-vertical stroke segments so cursive/italic handwriting can be deskewed upright for LSTM.
fn estimate_slant_tan(strokes: &[&Stroke]) -> f32 {
    let mut weighted_sum = 0.0_f32;
    let mut total_w = 0.0_f32;
    for s in strokes {
        for w in s.points.windows(2) {
            let mut dx = w[1].x - w[0].x;
            let mut dy = w[1].y - w[0].y;
            if dy.abs() < 1.5 {
                continue;
            }
            // Orient vector downward (+y)
            if dy < 0.0 {
                dx = -dx;
                dy = -dy;
            }
            let ratio = dx / dy;
            // Only count strokes within ±32° of vertical (tan(32°) ≈ 0.62)
            if ratio.abs() <= 0.62 {
                // Positive tan means leaning right: top is further right than bottom -> dx < 0 when going down!
                let slant = -ratio;
                weighted_sum += slant * dy;
                total_w += dy;
            }
        }
    }
    if total_w < 12.0 {
        0.0
    } else {
        (weighted_sum / total_w).clamp(-0.45, 0.45)
    }
}

/// Computes median height of non-tiny strokes so scaling targets ideal lowercase x-height (~42..50px)
/// rather than shrinking the whole line because of one tall ascender/descender!
fn median_stroke_height(strokes: &[&Stroke]) -> f32 {
    let mut hs: Vec<f32> = strokes
        .iter()
        .filter_map(|s| stroke_bbox(s))
        .map(|r| r.h)
        .filter(|&h| h >= 5.0)
        .collect();
    if hs.is_empty() {
        return 24.0;
    }
    hs.sort_by(|a, b| a.total_cmp(b));
    hs[hs.len() / 2]
}

/// Rasterizes `strokes` onto a clean solid-white bitmap with:
/// - median-height-aware scaling so lowercase letters hit ideal Tesseract 5 LSTM x-height
/// - crisp non-blobby stroke width (`stroke_px`, preventing `e/a/o/0/6/8/9` counters from closing!)
/// - optional horizontal shear deskew (`slant_tan`) to straighten italic/slanted handwriting
/// - smooth quadratic midpoint splines + single-point dot rendering
fn rasterize_strokes_ex(
    strokes: &[&Stroke],
    target_h_px: f32,
    pad_px: f32,
    stroke_px: f32,
    slant_tan: f32,
) -> Option<(Pixmap, f32)> {
    let b = union_bbox(strokes)?;
    let med_h = median_stroke_height(strokes).max(8.0);
    // Blend total height and median height so single tall letters don't crush lowercase x-height
    let eff_h = (b.h * 0.45 + med_h * 0.55).max(8.0);
    let raw_w = b.w.max(8.0);
    let raw_h = b.h.max(8.0);
    let mut scale = (target_h_px / eff_h).clamp(1.2, 5.5);
    if raw_w * scale + pad_px * 2.0 > 1800.0 {
        scale = ((1800.0 - pad_px * 2.0) / raw_w).max(0.8);
    }
    if raw_h * scale + pad_px * 2.0 > 1000.0 {
        scale = ((1000.0 - pad_px * 2.0) / raw_h).max(0.8);
    }

    let extra_shear = (raw_h * scale * slant_tan.abs()).ceil();
    let img_w = ((raw_w * scale + extra_shear + pad_px * 2.0).ceil() as u32).clamp(72, 1880);
    let img_h = ((raw_h * scale + pad_px * 2.0).ceil() as u32).clamp(64, 1080);
    let mut pm = Pixmap::new(img_w, img_h)?;
    pm.fill(Color::WHITE);

    let mut paint = Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;

    let cy_mid = b.y + b.h * 0.5;
    let x_shift = pad_px + extra_shear * 0.5;
    let map_pt = |x: f32, y: f32| -> (f32, f32) {
        let sx = (x - b.x + (y - cy_mid) * slant_tan) * scale + x_shift;
        let sy = (y - b.y) * scale + pad_px;
        (sx, sy)
    };

    let sw = stroke_px.clamp(2.1, 4.6);

    for s in strokes {
        if s.points.is_empty() {
            continue;
        }
        if s.points.len() == 1 || stroke_path_len(s) < 2.0 {
            let (cx, cy) = map_pt(s.points[0].x, s.points[0].y);
            if let Some(dot) = PathBuilder::from_circle(cx, cy, (sw * 0.72).max(2.2)) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
            continue;
        }

        let mut pb = PathBuilder::new();
        let (x0, y0) = map_pt(s.points[0].x, s.points[0].y);
        pb.move_to(x0, y0);
        if s.points.len() == 2 {
            let (x1, y1) = map_pt(s.points[1].x, s.points[1].y);
            pb.line_to(x1, y1);
        } else {
            for i in 1..s.points.len() - 1 {
                let (cx, cy) = map_pt(s.points[i].x, s.points[i].y);
                let (nx, ny) = map_pt(s.points[i + 1].x, s.points[i + 1].y);
                pb.quad_to(cx, cy, (cx + nx) * 0.5, (cy + ny) * 0.5);
            }
            let last = *s.points.last().unwrap();
            let (lx, ly) = map_pt(last.x, last.y);
            pb.line_to(lx, ly);
        }
        if let Some(path) = pb.finish() {
            let st = SkiaStroke {
                width: sw,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            pm.stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
    }
    Some((pm, scale))
}

fn stroke_path_len(s: &Stroke) -> f32 {
    s.points
        .windows(2)
        .map(|w| Point::new(w[0].x, w[0].y).dist(Point::new(w[1].x, w[1].y)))
        .sum()
}

/// Groups strokes into horizontal lines sorted top-to-bottom while keeping floating dots (`i`, `j`,
/// umlauts, periods) and crossbars attached to the nearest horizontally overlapping line!
fn group_strokes_into_lines<'a>(strokes: &[&'a Stroke]) -> Vec<Vec<&'a Stroke>> {
    let items: Vec<(&'a Stroke, Rect)> = strokes
        .iter()
        .filter_map(|&s| stroke_bbox(s).map(|r| (s, r)))
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    let med_h = median_stroke_height(strokes).max(10.0);
    // Separate main body strokes from tiny diacritic/dot strokes so dots never seed bogus lines
    let mut main_items: Vec<(&'a Stroke, Rect)> = Vec::new();
    let mut tiny_items: Vec<(&'a Stroke, Rect)> = Vec::new();
    for (s, r) in items {
        if r.h < med_h * 0.35 && r.w < med_h * 0.65 {
            tiny_items.push((s, r));
        } else {
            main_items.push((s, r));
        }
    }
    if main_items.is_empty() {
        main_items = tiny_items;
        tiny_items = Vec::new();
    }
    main_items.sort_by(|a, b| a.1.center().y.total_cmp(&b.1.center().y));

    let mut lines: Vec<(f32, f32, Vec<(&'a Stroke, Rect)>)> = Vec::new();
    for (s, r) in main_items {
        let cy = r.center().y;
        let placed = lines.iter_mut().find(|(y0, y1, _)| {
            let band_h = (*y1 - *y0).max(med_h);
            let overlap = (r.bottom().min(*y1) - r.y.max(*y0)).max(0.0);
            overlap > r.h.min(band_h) * 0.22
                || (cy >= *y0 - band_h * 0.28 && cy <= *y1 + band_h * 0.28)
        });
        if let Some((y0, y1, vec)) = placed {
            *y0 = y0.min(r.y);
            *y1 = y1.max(r.bottom());
            vec.push((s, r));
        } else {
            lines.push((r.y, r.bottom(), vec![(s, r)]));
        }
    }

    // Attach floating dots/accents/periods to the closest line in vertical distance
    for (s, r) in tiny_items {
        let cy = r.center().y;
        if let Some((_, _, best_vec)) = lines.iter_mut().min_by(|a, b| {
            let da = if cy < a.0 {
                a.0 - cy
            } else if cy > a.1 {
                cy - a.1
            } else {
                0.0
            };
            let db = if cy < b.0 {
                b.0 - cy
            } else if cy > b.1 {
                cy - b.1
            } else {
                0.0
            };
            da.total_cmp(&db)
        }) {
            best_vec.push((s, r));
        }
    }

    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines
        .into_iter()
        .map(|(_, _, v)| v.into_iter().map(|(s, _)| s).collect())
        .collect()
}

/// Scores an OCR text candidate: rewards real alphanumeric content & high confidence,
/// penalizes stray punctuation noise.
fn score_text_candidate(clean: &str, conf: f32) -> f32 {
    if clean.is_empty() {
        return -100.0;
    }
    let alnum = clean.chars().filter(|c| c.is_alphanumeric()).count() as f32;
    let junk = clean
        .chars()
        .filter(|c| !c.is_alphanumeric() && !c.is_whitespace() && !matches!(c, '.' | ',' | '?' | '!' | '-' | '\'' | ':' | ';'))
        .count() as f32;
    conf + alnum * 3.0 - junk * 8.0
}

/// Multi-pass handwritten text recognition across horizontal lines (deskewed + crisp stroke weights).
fn recognize_handwritten_text_lines(strokes: &[&Stroke], ocr: &mut LazyCropSession<'_>) -> String {
    let lines = group_strokes_into_lines(strokes);
    let mut out_lines: Vec<String> = Vec::new();

    for line in &lines {
        let slant = estimate_slant_tan(line);
        let variants: &[(f32, f32, f32)] = if slant.abs() > 0.08 {
            &[
                (52.0, 3.0, slant),
                (52.0, 3.0, 0.0),
                (44.0, 2.5, slant),
                (58.0, 3.8, 0.0),
            ]
        } else {
            &[(52.0, 3.0, 0.0), (44.0, 2.5, 0.0), (58.0, 3.8, 0.0)]
        };

        let mut best_text = String::new();
        let mut best_score = -100.0_f32;
        for &(target_h, sw, sk) in variants {
            let Some((pm, _)) = rasterize_strokes_ex(line, target_h, 40.0, sw, sk) else {
                continue;
            };
            let (gw, gh) = ocr.load_pixmap_gray(&pm);
            for (pi, &psm) in [PSM_SINGLE_LINE, PSM_SINGLE_WORD, PSM_SINGLE_BLOCK, PSM_SPARSE_TEXT]
                .iter()
                .enumerate()
            {
                // Skip block/sparse fallback PSMs once single-line/single-word already scored well.
                if pi >= 2 && !best_text.is_empty() && best_score >= 68.0 {
                    break;
                }
                let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
                let clean: String = txt.split_whitespace().collect::<Vec<_>>().join(" ");
                let score = score_text_candidate(&clean, conf);
                if score > best_score {
                    best_score = score;
                    best_text = clean;
                }
                if conf >= 75.0 && !best_text.is_empty() {
                    break;
                }
            }
            if best_score >= 82.0 {
                break;
            }
        }
        if !best_text.is_empty() {
            out_lines.push(best_text);
        }
    }

    if out_lines.is_empty() {
        let slant = estimate_slant_tan(strokes);
        if let Some((pm, _)) = rasterize_strokes_ex(strokes, 64.0, 44.0, 3.0, slant) {
            let (gw, gh) = ocr.load_pixmap_gray(&pm);
            let (txt, _) = ocr.recognize_loaded(gw, gh, PSM_SINGLE_BLOCK);
            let clean: String = txt.split_whitespace().collect::<Vec<_>>().join(" ");
            if !clean.is_empty() {
                return clean;
            }
        }
        "[handwriting]".to_string()
    } else {
        out_lines.join("\n")
    }
}

/// Top-level 2D math entry point: parses multi-line math blocks when distinct equations are stacked
/// vertically with wide empty gaps, while keeping fractions intact on their own line!
fn parse_math_lines(strokes: &[&Stroke], ocr: &mut LazyCropSession<'_>) -> String {
    // Detect fraction bar ONCE and forward the split directly (no duplicate detect_fraction_bar call!).
    if let Some(split) = detect_fraction_bar(strokes) {
        return parse_math_fraction_split(split, ocr, 0);
    }
    let b = match union_bbox(strokes) {
        Some(r) => r,
        None => return String::new(),
    };
    let med_h = median_stroke_height(strokes).max(14.0);
    // Only split into separate equations if vertical span is clearly multiple lines (> 2.4x median)
    if b.h > med_h * 2.4 {
        let lines = group_strokes_into_lines(strokes);
        if lines.len() > 1 {
            let mut parts = Vec::new();
            for line in &lines {
                let t = parse_math_region(line, ocr, 0);
                if !t.trim().is_empty() {
                    parts.push(t);
                }
            }
            if !parts.is_empty() {
                return parts.join(" \\\\ ");
            }
        }
    }
    parse_math_region_no_frac(strokes, ocr, 0)
}

fn parse_math_fraction_split(
    split: FractionSplit<'_>,
    ocr: &mut LazyCropSession<'_>,
    depth: usize,
) -> String {
    let (_bar_idx, num, den, left, right) = split;
    let mut parts = Vec::new();
    if !left.is_empty() {
        parts.push(parse_math_region(&left, ocr, depth + 1));
    }
    let num_tex = parse_math_region(&num, ocr, depth + 1);
    let den_tex = parse_math_region(&den, ocr, depth + 1);
    parts.push(format!(r"\frac{{{}}}{{{}}}", num_tex.trim(), den_tex.trim()));
    if !right.is_empty() {
        parts.push(parse_math_region(&right, ocr, depth + 1));
    }
    parts
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Recursively parses a 2D handwritten math region into LaTeX:
/// 1. Detects horizontal fraction bars (`\frac{num}{den}`)
/// 2. Detects square-root radical roofs (`\sqrt{radicand}`)
/// 3. Groups strokes into spatial clusters, classifies unambiguous geometric operators (`+`, `-`, `=`, `\cdot`),
///    and groups contiguous baseline runs TOGETHER so Tesseract 5 LSTM gets full horizontal context
///    (`3x`, `125`, `sin(x)`) instead of failing on isolated single glyphs!
fn parse_math_region(strokes: &[&Stroke], ocr: &mut LazyCropSession<'_>, depth: usize) -> String {
    if strokes.is_empty() || depth > 4 {
        return String::new();
    }

    // 1. Detect horizontal fraction bar with strokes BOTH above (numerator) AND below (denominator)
    if let Some(split) = detect_fraction_bar(strokes) {
        return parse_math_fraction_split(split, ocr, depth);
    }

    parse_math_region_no_frac(strokes, ocr, depth)
}

fn parse_math_region_no_frac(
    strokes: &[&Stroke],
    ocr: &mut LazyCropSession<'_>,
    depth: usize,
) -> String {
    if strokes.is_empty() || depth > 4 {
        return String::new();
    }

    // 2. Detect square root radical stroke enclosing inner strokes
    if let Some((radicand, left, right)) = detect_sqrt_radical(strokes) {
        let mut parts = Vec::new();
        if !left.is_empty() {
            parts.push(parse_math_region(&left, ocr, depth + 1));
        }
        let inner = parse_math_region(&radicand, ocr, depth + 1);
        parts.push(format!(r"\sqrt{{{}}}", inner.trim()));
        if !right.is_empty() {
            parts.push(parse_math_region(&right, ocr, depth + 1));
        }
        return parts
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }

    // 3. Segment into left-to-right spatial symbol clusters
    let clusters = segment_math_clusters(strokes);
    if clusters.is_empty() {
        return String::new();
    }

    // 4. Tag each cluster as: Geometric Operator | Superscript | Subscript | Baseline Run Item
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ClusterRole {
        GeoOp,
        Sup,
        Sub,
        Base,
    }

    let mut roles: Vec<(ClusterRole, Option<String>)> = Vec::with_capacity(clusters.len());
    let mut last_base_rect: Option<Rect> = None;
    for (idx, (r, cstrokes)) in clusters.iter().enumerate() {
        if let Some(op) = classify_geometric_operator(cstrokes, *r) {
            roles.push((ClusterRole::GeoOp, Some(op)));
            continue;
        }
        let mut role = ClusterRole::Base;
        if idx > 0 {
            if let Some(br) = last_base_rect {
                let prev_is_op = roles[idx - 1].0 == ClusterRole::GeoOp;
                if !prev_is_op
                    && r.h < br.h * 0.82
                    && r.x >= br.x
                    && r.x <= br.right() + br.w.max(18.0) * 0.95
                {
                    if r.center().y < br.y + br.h * 0.36 && r.bottom() < br.bottom() - br.h * 0.22 {
                        role = ClusterRole::Sup;
                    } else if r.center().y > br.y + br.h * 0.68 && r.y > br.y + br.h * 0.30 {
                        role = ClusterRole::Sub;
                    }
                }
            }
        }
        if role == ClusterRole::Base {
            last_base_rect = Some(*r);
        }
        roles.push((role, None));
    }

    // 5. Recognize contiguous Baseline runs TOGETHER (so Tesseract LSTM sees `3x`, `12`, `sin(x)` in context!)
    let mut out = String::new();
    let mut i = 0;
    while i < clusters.len() {
        match roles[i].0 {
            ClusterRole::GeoOp => {
                let op = roles[i].1.as_deref().unwrap_or("");
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(op);
                out.push(' ');
                i += 1;
            }
            ClusterRole::Sup => {
                // Collect consecutive superscript clusters together (e.g. `^{2x}` or `^{-1}`)
                let mut run_strokes: Vec<&Stroke> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Sup {
                    run_strokes.extend_from_slice(&clusters[i].1);
                    i += 1;
                }
                let txt = recognize_math_run(&run_strokes, ocr);
                if !txt.is_empty() {
                    out.push_str(&format!("^{{{}}}", txt));
                }
            }
            ClusterRole::Sub => {
                let mut run_strokes: Vec<&Stroke> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Sub {
                    run_strokes.extend_from_slice(&clusters[i].1);
                    i += 1;
                }
                let txt = recognize_math_run(&run_strokes, ocr);
                if !txt.is_empty() {
                    out.push_str(&format!("_{{{}}}", txt));
                }
            }
            ClusterRole::Base => {
                let mut run_strokes: Vec<&Stroke> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Base {
                    run_strokes.extend_from_slice(&clusters[i].1);
                    i += 1;
                }
                let txt = recognize_math_run(&run_strokes, ocr);
                if !txt.is_empty() {
                    out.push_str(&txt);
                }
            }
        }
    }

    // Fallback: if structural assembly produced empty output, run full-line math OCR once
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        return recognize_math_run(strokes, ocr);
    }
    trimmed
}

/// Recognizes a contiguous horizontal math run (1+ characters on the same baseline) using
/// multi-pass dictionary-free whitelisted LSTM OCR + geometric single-glyph tie-breaker.
fn recognize_math_run(strokes: &[&Stroke], ocr: &mut LazyCropSession<'_>) -> String {
    if strokes.is_empty() {
        return String::new();
    }
    let Some(r) = union_bbox(strokes) else {
        return String::new();
    };
    if let Some(op) = classify_geometric_operator(strokes, r) {
        return op;
    }

    let slant = estimate_slant_tan(strokes);
    let is_wide = r.w > r.h * 1.25;
    let psms = if is_wide {
        [PSM_SINGLE_LINE, PSM_SINGLE_WORD, PSM_SINGLE_BLOCK]
    } else {
        [PSM_SINGLE_WORD, PSM_SINGLE_LINE, PSM_SINGLE_CHAR]
    };
    let variants: &[(f32, f32, f32)] = if slant.abs() > 0.08 {
        &[(56.0, 3.0, slant), (56.0, 3.0, 0.0), (48.0, 2.4, slant)]
    } else {
        &[(56.0, 3.0, 0.0), (48.0, 2.4, 0.0), (62.0, 3.8, 0.0)]
    };

    let mut best_txt = String::new();
    let mut best_score = -100.0_f32;
    for &(target_h, sw, sk) in variants {
        let Some((pm, _)) = rasterize_strokes_ex(strokes, target_h, 42.0, sw, sk) else {
            continue;
        };
        let (gw, gh) = ocr.load_pixmap_gray(&pm);
        for psm in psms {
            let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
            let clean = txt.trim().replace(' ', "");
            if !clean.is_empty() {
                let alnum = clean.chars().filter(|c| c.is_alphanumeric()).count() as f32;
                let score = conf + alnum * 3.0;
                if score > best_score {
                    best_score = score;
                    best_txt = clean;
                }
                if conf >= 72.0 {
                    break;
                }
            }
        }
        if best_score >= 82.0 {
            break;
        }
    }

    if best_txt.is_empty() {
        if let Some(geo) = classify_single_glyph_fallback(strokes, r) {
            return geo;
        }
    }
    best_txt
}

fn is_horizontal_bar(s: &Stroke, r: Rect) -> bool {
    if r.w < 12.0 || r.w < r.h * 1.9 {
        return false;
    }
    if s.points.len() < 2 {
        return false;
    }
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let dx = (last.x - first.x).abs();
    let dy = (last.y - first.y).abs();
    let chord = Point::new(first.x, first.y).dist(Point::new(last.x, last.y)).max(1.0);
    let len = stroke_path_len(s);
    dx >= r.w * 0.72 && dy <= r.h.max(6.0) * 0.85 && len <= chord * 1.35
}

fn is_vertical_bar(s: &Stroke, r: Rect) -> bool {
    if r.h < 10.0 || r.h < r.w * 1.9 || s.points.len() < 2 {
        return false;
    }
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let dy = (last.y - first.y).abs();
    let chord = Point::new(first.x, first.y).dist(Point::new(last.x, last.y)).max(1.0);
    let len = stroke_path_len(s);
    dy >= r.h * 0.72 && len <= chord * 1.32
}

/// Strictly classifies unambiguous geometric math operators (`+`, `-`, `=`, `\cdot`) without
/// falsely triggering on letters like `t`, `f`, `x`, or `4`.
fn classify_geometric_operator(strokes: &[&Stroke], r: Rect) -> Option<String> {
    if strokes.len() == 1 {
        let s = strokes[0];
        if r.w < 7.0 && r.h < 7.0 {
            return Some(r"\cdot".to_string());
        }
        if is_horizontal_bar(s, r) {
            return Some("-".to_string());
        }
        return None;
    }
    if strokes.len() == 2 {
        let b0 = stroke_bbox(strokes[0])?;
        let b1 = stroke_bbox(strokes[1])?;
        if is_horizontal_bar(strokes[0], b0) && is_horizontal_bar(strokes[1], b1) {
            // Parallel stacked bars -> `=`
            let horiz_ov = (b0.right().min(b1.right()) - b0.x.max(b1.x)).max(0.0);
            if horiz_ov > b0.w.min(b1.w) * 0.45 {
                return Some("=".to_string());
            }
        }
        // Strict `+`: one straight horizontal bar + one straight vertical bar crossing near BOTH centers
        let (hbar, vbar) = if is_horizontal_bar(strokes[0], b0) && is_vertical_bar(strokes[1], b1) {
            (b0, b1)
        } else if is_horizontal_bar(strokes[1], b1) && is_vertical_bar(strokes[0], b0) {
            (b1, b0)
        } else {
            return None;
        };
        let aspect = hbar.w / vbar.h.max(1.0);
        let cx_rel = (vbar.center().x - hbar.x) / hbar.w.max(1.0);
        let cy_rel = (hbar.center().y - vbar.y) / vbar.h.max(1.0);
        if (0.45..=2.2).contains(&aspect)
            && (0.25..=0.75).contains(&cx_rel)
            && (0.25..=0.75).contains(&cy_rel)
            && hbar.inflate(3.0).intersects(&vbar)
        {
            return Some("+".to_string());
        }
    }
    None
}

/// Pure-geometry fallback for simple isolated symbols if Tesseract returns empty.
fn classify_single_glyph_fallback(strokes: &[&Stroke], r: Rect) -> Option<String> {
    if strokes.len() == 1 {
        let s = strokes[0];
        if is_vertical_bar(s, r) {
            return Some("1".to_string());
        }
        if s.points.len() >= 2 {
            let p0 = s.points[0];
            let p1 = *s.points.last().unwrap();
            let dx = p1.x - p0.x;
            let dy = p1.y - p0.y;
            // Closed loop -> '0'
            let start_end = Point::new(p0.x, p0.y).dist(Point::new(p1.x, p1.y));
            if start_end < r.w.max(r.h) * 0.35 && stroke_path_len(s) > (r.w + r.h) * 1.3 {
                return Some("0".to_string());
            }
            // Diagonal slash `/`
            if dx.abs() > r.w * 0.65 && dy.abs() > r.h * 0.65 && stroke_path_len(s) < (r.w + r.h) * 1.15 {
                if (dx > 0.0 && dy < 0.0) || (dx < 0.0 && dy > 0.0) {
                    return Some("/".to_string());
                }
            }
        }
    }
    None
}

type FractionSplit<'a> = (
    usize,
    Vec<&'a Stroke>,
    Vec<&'a Stroke>,
    Vec<&'a Stroke>,
    Vec<&'a Stroke>,
);

fn detect_fraction_bar<'a>(strokes: &[&'a Stroke]) -> Option<FractionSplit<'a>> {
    if strokes.len() < 3 {
        return None;
    }
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return None;
    }
    let mut best: Option<(f32, FractionSplit<'a>)> = None;
    for (i, s) in strokes.iter().enumerate() {
        let br = boxes[i];
        if !is_horizontal_bar(s, br) || br.w < 18.0 {
            continue;
        }
        let mut num = Vec::new();
        let mut den = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();
        let bar_y = br.center().y;
        let x_pad = (br.w * 0.14).clamp(4.0, 16.0);
        for (j, sj) in strokes.iter().enumerate() {
            if j == i {
                continue;
            }
            let rj = boxes[j];
            let cx = rj.center().x;
            if cx >= br.x - x_pad && cx <= br.right() + x_pad {
                if rj.center().y < bar_y - 2.0 {
                    num.push(*sj);
                } else if rj.center().y > bar_y + 2.0 {
                    den.push(*sj);
                }
            } else if cx < br.x - x_pad {
                left.push(*sj);
            } else {
                right.push(*sj);
            }
        }
        if !num.is_empty() && !den.is_empty() {
            if best.as_ref().map_or(true, |(w, _)| br.w > *w) {
                best = Some((br.w, (i, num, den, left, right)));
            }
        }
    }
    best.map(|(_, split)| split)
}

type SqrtSplit<'a> = (Vec<&'a Stroke>, Vec<&'a Stroke>, Vec<&'a Stroke>);

fn detect_sqrt_radical<'a>(strokes: &[&'a Stroke]) -> Option<SqrtSplit<'a>> {
    if strokes.len() < 2 {
        return None;
    }
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return None;
    }
    for (i, s) in strokes.iter().enumerate() {
        let r = boxes[i];
        if r.w < 24.0 || r.h < 16.0 || s.points.len() < 4 {
            continue;
        }
        let mut has_left_dip = false;
        let mut has_top_roof = false;
        let mut roof_right_x = r.x;
        for pt in &s.points {
            if pt.x < r.x + r.w * 0.45 && pt.y > r.y + r.h * 0.65 {
                has_left_dip = true;
            }
            if pt.x > r.x + r.w * 0.45 && pt.y < r.y + r.h * 0.35 {
                has_top_roof = true;
                roof_right_x = roof_right_x.max(pt.x);
            }
        }
        if !has_left_dip || !has_top_roof || roof_right_x < r.x + r.w * 0.78 {
            continue;
        }
        let inner_box =
            Rect::from_ltrb(r.x + r.w * 0.20, r.y + r.h * 0.12, r.right() + 6.0, r.bottom() + 8.0);
        let mut radicand = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();
        for (j, sj) in strokes.iter().enumerate() {
            if j == i {
                continue;
            }
            let rj = boxes[j];
            let c = rj.center();
            if inner_box.contains_point(c) {
                radicand.push(*sj);
            } else if c.x < r.x {
                left.push(*sj);
            } else {
                right.push(*sj);
            }
        }
        if !radicand.is_empty() {
            return Some((radicand, left, right));
        }
    }
    None
}

/// Groups strokes into spatial symbol clusters (merging crossing/overlapping strokes like `+`, `=`, `x`, `t`, `i`).
fn segment_math_clusters<'a>(strokes: &[&'a Stroke]) -> Vec<(Rect, Vec<&'a Stroke>)> {
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return Vec::new();
    }
    let n = strokes.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    let union = |p: &mut [usize], a: usize, b: usize| {
        let ra = find(p, a);
        let rb = find(p, b);
        if ra != rb {
            p[ra] = rb;
        }
    };

    // Precompute per-stroke horizontal-bar and tiny-dot flags once in O(n) before the O(n^2) pair loop.
    let is_hbar: Vec<bool> = (0..n)
        .map(|i| is_horizontal_bar(strokes[i], boxes[i]))
        .collect();
    let is_dot: Vec<bool> = (0..n)
        .map(|i| boxes[i].w < 8.0 && boxes[i].h < 8.0)
        .collect();

    for i in 0..n {
        let a = boxes[i];
        let a_hbar = is_hbar[i];
        let a_dot = is_dot[i];
        let a_inf = a.inflate(3.0);
        for j in (i + 1)..n {
            let b = boxes[j];
            if a_inf.intersects(&b) {
                union(&mut parent, i, j);
                continue;
            }
            let horiz_overlap = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
            let min_w = a.w.min(b.w).max(1.0);
            let vert_gap = (a.y.max(b.y) - a.bottom().min(b.bottom())).max(0.0);
            if horiz_overlap > min_w * 0.55 && vert_gap < 14.0 {
                if (a_hbar && is_hbar[j]) || a_dot || is_dot[j] {
                    union(&mut parent, i, j);
                }
            }
        }
    }

    let mut groups: std::collections::BTreeMap<usize, Vec<usize>> = std::collections::BTreeMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }

    let mut out: Vec<(Rect, Vec<&'a Stroke>)> = groups
        .into_values()
        .filter_map(|idxs| {
            let grp: Vec<&'a Stroke> = idxs.iter().map(|&i| strokes[i]).collect();
            let rect = union_bbox(&grp)?;
            Some((rect, grp))
        })
        .collect();
    out.sort_by(|a, b| a.0.x.total_cmp(&b.0.x));
    out
}

/// Cleans OCR'd handwritten math text into clean `$...$` LaTeX syntax.
pub fn normalize_handwritten_to_latex(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return "$ $".to_string();
    }
    let mut s = t
        .replace("+-", r"\pm ")
        .replace("<=", r"\leq ")
        .replace(">=", r"\geq ")
        .replace("!=", r"\neq ")
        .replace("->", r"\to ")
        .replace("=>", r"\Rightarrow ")
        .replace("sqrt(", r"\sqrt{")
        .replace("pi", r"\pi ")
        .replace("alpha", r"\alpha ")
        .replace("beta", r"\beta ")
        .replace("theta", r"\theta ")
        .replace("delta", r"\delta ")
        .replace("Delta", r"\Delta ")
        .replace("sigma", r"\sigma ")
        .replace("omega", r"\omega ")
        .replace("infinity", r"\infty ");
    if s.contains(r"\sqrt{") && !s.contains('}') {
        s = s.replace(')', "}");
    }
    if s.starts_with('$') && s.ends_with('$') {
        s
    } else {
        format!("${}$", s.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::StrokePoint;

    fn seg_stroke(id: u64, pts: &[(f32, f32)]) -> Stroke {
        Stroke {
            id,
            page_index: 0,
            tool: StrokeTool::Pen,
            color: [20, 24, 34, 255],
            base_width: 2.5,
            points: pts
                .iter()
                .map(|&(x, y)| StrokePoint::new(x, y, 0.75, 0.0, 0.0))
                .collect(),
        }
    }

    #[test]
    fn offline_handwriting_and_2d_math_recognizes_real_characters_and_fractions() {
        let ocr = HybridOcrBackend::default();

        // Draw crisp handwritten "A + 2"
        let strokes_apb = vec![
            seg_stroke(1, &[(20.0, 60.0), (35.0, 20.0), (50.0, 60.0)]),
            seg_stroke(2, &[(26.0, 46.0), (44.0, 46.0)]),
            seg_stroke(3, &[(66.0, 40.0), (88.0, 40.0)]),
            seg_stroke(4, &[(77.0, 28.0), (77.0, 52.0)]),
            seg_stroke(
                5,
                &[
                    (104.0, 28.0),
                    (112.0, 20.0),
                    (124.0, 22.0),
                    (126.0, 32.0),
                    (116.0, 44.0),
                    (104.0, 58.0),
                    (128.0, 58.0),
                ],
            ),
        ];
        let math_f = convert_strokes_to_field(0, &strokes_apb, &ocr, true).unwrap();
        assert_eq!(math_f.source, FieldSource::Manual);
        assert!(math_f.font_hint.is_some());
        assert!(
            math_f.value.contains('+'),
            "expected '+' operator in recognized math, got {:?}",
            math_f.value
        );
        assert!(
            math_f.value.contains('2') || math_f.value.contains('A'),
            "expected real recognized glyph ('A' or '2'), got {:?}",
            math_f.value
        );

        // Draw a 2D fraction: "1" above a horizontal bar, "2" below -> must emit `\frac{...}{...}`!
        let strokes_frac = vec![
            seg_stroke(10, &[(110.0, 26.0), (118.0, 20.0), (118.0, 52.0)]),
            seg_stroke(11, &[(108.0, 52.0), (128.0, 52.0)]),
            seg_stroke(12, &[(90.0, 66.0), (146.0, 66.0)]),
            seg_stroke(
                13,
                &[
                    (106.0, 82.0),
                    (114.0, 74.0),
                    (126.0, 76.0),
                    (128.0, 86.0),
                    (118.0, 98.0),
                    (106.0, 112.0),
                    (130.0, 112.0),
                ],
            ),
        ];
        let frac_f = convert_strokes_to_field(0, &strokes_frac, &ocr, true).unwrap();
        assert!(
            frac_f.value.contains(r"\frac{"),
            "2D fraction strokes must recognize \\frac{{...}}{{...}}, got {:?}",
            frac_f.value
        );
        assert!(frac_f.handwritten_source.is_some());
    }
}
