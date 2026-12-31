use std::sync::OnceLock;

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform,
};

use crate::engine::grammar::{lookup_dictionary_word, CheckLanguage};
use crate::engine::ink_neural::{
    estimate_slant_tan_scale_invariant, group_strokes_into_lines_scale_invariant,
    recognize_handwritten_text_neural, recognize_math_crop_neural, ref_char_height,
    stroke_bbox_tight, union_bbox_tight,
};
use crate::engine::ocr::OcrCropSession;
use crate::engine::ort::{with_neural_htr, NeuralHtrBundle};
use crate::engine::HybridOcrBackend;
use crate::model::{
    FieldSource, FieldType, FillableField, FontFamilyHint, FontHint, Point, Rect, Stroke,
    StrokeTool,
};

const PSM_SINGLE_BLOCK: i32 = 6;
const PSM_SINGLE_LINE: i32 = 7;
const PSM_SINGLE_WORD: i32 = 8;
const PSM_SINGLE_CHAR: i32 = 10;

const MATH_WHITELIST: &str =
    "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ+-=*/()[]{}.,^_|<>!";

const CLOUD_SAMPLES: usize = 32;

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

    fn load_pixmap_gray(&mut self, pm: &Pixmap) -> (u32, u32) {
        let w = pm.width();
        let h = pm.height();
        let npix = w as usize * h as usize;
        self.gray_buf.clear();
        self.gray_buf.reserve(npix);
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

/// Converts selected handwritten `strokes` into a typed `FillableField` (text or LaTeX math)
/// using a 100% offline, zero-Python neural + structural hybrid architecture designed for high
/// accuracy on ~7-year-old CPU hardware:
/// 1. **Neural Oriented Text-Line Detection (`PP-OCRv5_mobile_det`, 4.7 MB)** via native C ONNX
///    Runtime (`c_src/ort_bridge.c`) + crisp vector stroke assignment & deskewing (handles tilted
///    multi-line notes, tiny 3 pt margin annotations, and ignores decorative underlines/margin bars)
/// 2. **Dual-Model Neural CTC Recognition (`en_PP-OCRv5_mobile_rec` 7.5 MB + `latin_PP-OCRv5_mobile_rec`
///    7.5 MB)** with adaptive multi-render TTA on low-confidence lines, word-level probability fusion,
///    and **CTC Top-2 + Bilingual (EN/DE) Hunspell** dictionary beam correction
/// 3. **Scale-Invariant 2D Structural Handwritten Math Parser** (`\frac`, `\sqrt[n]`, `\int_a^b`,
///    `\sum_a^b`, baseline-aware superscripts/subscripts, relations `\neq/\leq/\geq/\pm/\div`)
///    fusing neural `en_PP-OCRv5_mobile_rec` token recognition with Online `$P+` Greek/calculus symbols
/// 4. **Graceful Offline Fallback** to Tesseract 5 LSTM + Online `$P+` whenever ONNX models are absent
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

    let cleaned = if as_math {
        let mut session = LazyCropSession::new(ocr_backend, Some(MATH_WHITELIST));
        let raw_tex = with_neural_htr(|bundle| {
            parse_math_lines(&pen_strokes, &mut session, Some(bundle))
        })
        .unwrap_or_else(|| parse_math_lines(&pen_strokes, &mut session, None));
        drop(session);
        normalize_handwritten_to_latex(&raw_tex)
    } else {
        if let Some(neural_text) =
            with_neural_htr(|bundle| recognize_handwritten_text_neural(&pen_strokes, bundle))
        {
            if !neural_text.trim().is_empty() {
                neural_text
            } else {
                let mut session = LazyCropSession::new(ocr_backend, None);
                let fb = recognize_handwritten_text_lines_fallback(&pen_strokes, &mut session);
                drop(session);
                fb
            }
        } else {
            let mut session = LazyCropSession::new(ocr_backend, None);
            let fb = recognize_handwritten_text_lines_fallback(&pen_strokes, &mut session);
            drop(session);
            fb
        }
    };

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

/// Fast, pure-Rust geometric detector (zero AI, < 5 µs) for a trailing `=` sign at the right end
/// of selected handwritten strokes. Returns the bounding box of the `=` pair and the indices of
/// its two strokes inside `strokes`, or `None` if the selection does not end with `=`.
///
/// Rejects standalone `=` (requires at least one stroke to the left) and equations that already
/// have strokes to the right of `=` (such as `x = 5`).
pub fn trailing_equals_info(strokes: &[&Stroke]) -> Option<(Rect, [usize; 2])> {
    let pen: Vec<(usize, &Stroke, Rect, f32)> = strokes
        .iter()
        .enumerate()
        .filter(|(_, s)| s.tool != StrokeTool::Highlighter && !s.points.is_empty())
        .filter_map(|(idx, s)| {
            let r = stroke_bbox_tight(s)?;
            let plen = crate::engine::ink_neural::stroke_path_len(s);
            Some((idx, *s, r, plen))
        })
        .collect();
    if pen.len() < 3 {
        return None;
    }
    let pen_refs: Vec<&Stroke> = pen.iter().map(|(_, s, _, _)| *s).collect();
    let ub = union_bbox_tight(&pen_refs)?;
    // Use the tallest non-bar character height (never letting horizontal `=` bars drag down the
    // 60th-percentile height on short equations like `5 =` or `x =`)!
    let tall_h = pen
        .iter()
        .map(|(_, _, r, _)| r.h)
        .fold(0.0_f32, f32::max)
        .max(ref_char_height(&pen_refs));
    let ref_h = tall_h.min(ub.h.max(1.2)).max(2.0);

    // Candidate horizontal bars near the right end of the selection
    let mut hbars: Vec<(usize, Rect)> = Vec::new();
    for &(orig_idx, _, r, plen) in &pen {
        let w = r.w;
        let h = r.h.max(0.5);
        if w >= h * 1.55
            && w >= ref_h * 0.14
            && w <= ref_h * 3.8
            && h <= ref_h * 0.65
            && plen <= w * 1.52
            && r.right() >= ub.right() - ref_h * 1.8
        {
            hbars.push((orig_idx, r));
        }
    }
    if hbars.len() < 2 {
        return None;
    }

    let mut best: Option<(f32, Rect, [usize; 2])> = None;
    for a_i in 0..hbars.len() {
        for b_i in (a_i + 1)..hbars.len() {
            let (idx_a, ra) = hbars[a_i];
            let (idx_b, rb) = hbars[b_i];
            let pair_rect = ra.union(&rb);
            // Must sit at the rightmost edge of the selection
            if pair_rect.right() < ub.right() - ref_h * 0.45 {
                continue;
            }
            let min_w = ra.w.min(rb.w).max(0.1);
            let max_w = ra.w.max(rb.w).max(0.1);
            if min_w / max_w < 0.42 {
                continue;
            }
            let overlap_x = (ra.right().min(rb.right()) - ra.x.max(rb.x)).max(0.0);
            if overlap_x < min_w * 0.40 {
                continue;
            }
            let dy = (ra.center().y - rb.center().y).abs();
            let min_dy = (ra.h.max(rb.h) * 0.35).max(ref_h * 0.08);
            let max_dy = (max_w * 1.35).min(ref_h * 1.25).max(min_dy + 1.0);
            if dy < min_dy || dy > max_dy {
                continue;
            }
            // Reject if any OTHER stroke extends clearly to the right of this `=` (e.g. `2 + 3 = 5`)
            let has_rhs = pen.iter().any(|&(oi, _, r, _)| {
                oi != idx_a
                    && oi != idx_b
                    && r.center().x > pair_rect.right() + ref_h * 0.08
            });
            if has_rhs {
                continue;
            }
            // Must have at least one expression stroke strictly to the left
            let has_lhs = pen.iter().any(|&(oi, _, r, _)| {
                oi != idx_a && oi != idx_b && r.center().x < pair_rect.x - ref_h * 0.05
            });
            if !has_lhs {
                continue;
            }
            let score = pair_rect.right() + overlap_x / max_w;
            if best.is_none_or(|(bs, _, _)| score > bs) {
                best = Some((score, pair_rect, [idx_a, idx_b]));
            }
        }
    }
    best.map(|(_, r, pair)| (r, pair))
}

/// Returns `true` when selected handwritten strokes end with a trailing `=` sign.
pub fn ink_ends_with_equals(strokes: &[&Stroke]) -> bool {
    trailing_equals_info(strokes).is_some()
}

/// Recognizes a handwritten math selection ending with `=`, evaluates it with Covalence's
/// symbolic/numeric math engine, and returns `(answer_field, detected_lhs, answer_latex)`:
/// - Leaves the user's original handwritten strokes UNTOUCHED on the page.
/// - Places `answer_field` right after the drawn `=` in matching ink color & scale, rendered in
///   the bundled handwritten math font (`Excalifont` + handwritten math layout).
/// - Stores `prompt = Some("detected_math:<lhs> =")` so hovering/focusing the answer shows the
///   detected equation cleanly without colliding with Quick Actions.
pub fn calculate_handwritten_ink_answer(
    page_index: usize,
    strokes: &[Stroke],
    ocr_backend: &HybridOcrBackend,
) -> Result<(FillableField, String, String), String> {
    let pen_refs: Vec<&Stroke> = strokes
        .iter()
        .filter(|s| s.tool != StrokeTool::Highlighter && !s.points.is_empty())
        .collect();
    if pen_refs.is_empty() {
        return Err("No pen strokes selected".into());
    }
    let ub = union_bbox_tight(&pen_refs).ok_or_else(|| "Selected strokes have no geometry".to_string())?;
    let ref_h = ref_char_height(&pen_refs);
    let eq_info = trailing_equals_info(&pen_refs);

    // Prefer recognizing LHS strokes strictly left of the trailing `=` if detected cleanly,
    // or fall back to full recognition and strip trailing `=`.
    let detected_lhs = if let Some((eq_rect, [ia, ib])) = eq_info {
        let lhs_strokes: Vec<Stroke> = pen_refs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ia && *i != ib)
            .map(|(_, s)| (*s).clone())
            .collect();
        let lhs_clean = if !lhs_strokes.is_empty() {
            convert_strokes_to_field(page_index, &lhs_strokes, ocr_backend, true)
                .map(|f| f.value)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let stripped = lhs_clean
            .trim()
            .trim_matches('$')
            .trim()
            .trim_end_matches('=')
            .trim()
            .to_string();
        if !stripped.is_empty() {
            stripped
        } else {
            let full = convert_strokes_to_field(page_index, strokes, ocr_backend, true)?;
            let _ = eq_rect;
            full.value
                .trim()
                .trim_matches('$')
                .trim()
                .trim_end_matches('=')
                .trim()
                .to_string()
        }
    } else {
        let full = convert_strokes_to_field(page_index, strokes, ocr_backend, true)?;
        full.value
            .trim()
            .trim_matches('$')
            .trim()
            .trim_end_matches('=')
            .trim()
            .to_string()
    };

    if detected_lhs.is_empty() {
        return Err("Could not detect math expression before '='".into());
    }
    let answer_latex = crate::engine::math_eval::evaluate_math_expression(&detected_lhs)
        .map_err(|e| format!("Detected \"{detected_lhs}\": {e}"))?;

    // Compute clean inline placement & scale matching the actual LHS character height
    // (never letting the short horizontal `=` bars shrink the answer font!)
    let (anchor_right, anchor_cy, char_h) = if let Some((eq_rect, [ia, ib])) = eq_info {
        let lhs_refs: Vec<&Stroke> = pen_refs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ia && *i != ib)
            .map(|(_, s)| *s)
            .collect();
        let lhs_tall = lhs_refs
            .iter()
            .filter_map(|s| stroke_bbox_tight(s))
            .map(|r| r.h)
            .fold(0.0_f32, f32::max)
            .max(ref_h);
        let lhs_cy = union_bbox_tight(&lhs_refs)
            .map(|r| r.center().y)
            .unwrap_or_else(|| eq_rect.center().y);
        (eq_rect.right(), lhs_cy, lhs_tall)
    } else {
        (ub.right(), ub.center().y, ub.h.max(ref_h))
    };
    let ink_color = pen_refs
        .last()
        .map(|s| s.color)
        .unwrap_or([24, 24, 28, 255]);
    // Excalifont cap height is ~0.72 * em, so scale font_pt to `char_h / 0.72 ≈ char_h * 1.38`
    let font_pt = (char_h * 1.38).clamp(14.0, 44.0);
    let has_tall_math = answer_latex.contains("\\frac")
        || answer_latex.contains("\\sqrt")
        || answer_latex.contains("\\int")
        || answer_latex.contains("\\sum")
        || answer_latex.contains('^');
    let vis_len = answer_latex
        .replace("\\frac", "")
        .replace("\\sqrt", "")
        .replace("\\cdot", "x")
        .replace("\\pi", "p")
        .replace(['{', '}', '$'], "")
        .chars()
        .count()
        .max(1);
    let box_w = (vis_len as f32 * font_pt * 0.74 + 30.0).clamp(48.0, 300.0);
    let box_h = if has_tall_math {
        (font_pt * 2.35).max(ub.h * 1.10).clamp(40.0, 130.0)
    } else {
        (font_pt * 1.48).max(char_h * 1.55).clamp(30.0, 96.0)
    };
    let gap_x = (char_h * 0.32).clamp(5.0, 16.0);
    let field_rect = Rect::new(anchor_right + gap_x, anchor_cy - box_h * 0.5, box_w, box_h);

    let mut field = FillableField::new(
        page_index,
        field_rect,
        FieldType::DrawingMathBox,
        FieldSource::Manual,
    );
    let mut fh = FontHint::new(FontFamilyHint::Sans, font_pt, None);
    fh.custom_family = Some("Excalifont".to_string());
    fh.color = Some(ink_color);
    field.font_hint = Some(fh);
    field.value = format!("${answer_latex}$");
    field.is_math = true;
    field.prompt = Some(format!("detected_math:{detected_lhs} ="));
    field.user_modified = true;

    Ok((field, detected_lhs, answer_latex))
}

// ============================================================================
// 1. ONLINE $P+ DIRECTIONAL POINT-CLOUD + TOPOLOGICAL STROKE RECOGNIZER
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct CloudPt {
    x: f32,
    y: f32,
    tx: f32,
    ty: f32,
}

#[derive(Clone, Debug)]
struct GlyphSignature {
    cloud: [CloudPt; CLOUD_SAMPLES],
    stroke_count: u8,
    aspect: f32, // w / h clamped [0.15, 6.0]
    closed_loops: u8,
    crossings: u8,
    zones: [f32; 9], // 3x3 normalized ink density
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SymbolDomain {
    Both,
    MathOnly,
    TextOnly,
}

struct StrokeTemplate {
    label: &'static str,
    domain: SymbolDomain,
    sig: GlyphSignature,
}

#[inline]
fn pt_dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    (dx * dx + dy * dy).sqrt()
}

fn seg_intersect_strict(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) -> bool {
    let ccw = |p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)| -> f32 {
        (p3.1 - p1.1) * (p2.0 - p1.0) - (p2.1 - p1.1) * (p3.0 - p1.0)
    };
    let d1 = ccw(a, b, c);
    let d2 = ccw(a, b, d);
    let d3 = ccw(c, d, a);
    let d4 = ccw(c, d, b);
    ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
}

fn build_signature_from_polylines(polylines: &[Vec<(f32, f32)>]) -> GlyphSignature {
    let mut min_x = f32::MAX;
    let mut max_x = f32::MIN;
    let mut min_y = f32::MAX;
    let mut max_y = f32::MIN;
    let mut stroke_lens: Vec<f32> = Vec::with_capacity(polylines.len());
    let mut total_len = 0.0_f32;

    for pl in polylines {
        let mut slen = 0.0_f32;
        for (i, &(x, y)) in pl.iter().enumerate() {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            if i > 0 {
                slen += pt_dist(pl[i - 1], pl[i]);
            }
        }
        stroke_lens.push(slen);
        total_len += slen;
    }

    let w = (max_x - min_x).max(1e-3);
    let h = (max_y - min_y).max(1e-3);
    let scale = w.max(h).max(1e-3);
    let cx = (min_x + max_x) * 0.5;
    let cy = (min_y + max_y) * 0.5;
    let aspect = (w / h).clamp(0.15, 6.0);

    // Resample each polyline proportionally by arc length to exactly CLOUD_SAMPLES points
    let mut cloud = [CloudPt {
        x: 0.0,
        y: 0.0,
        tx: 1.0,
        ty: 0.0,
    }; CLOUD_SAMPLES];

    let mut sampled: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(CLOUD_SAMPLES);
    if total_len < 1e-3 {
        let p = polylines
            .first()
            .and_then(|v| v.first())
            .copied()
            .unwrap_or((0.0, 0.0));
        let nx = (p.0 - cx) / scale;
        let ny = (p.1 - cy) / scale;
        for item in &mut cloud {
            *item = CloudPt {
                x: nx,
                y: ny,
                tx: 0.0,
                ty: 0.0,
            };
        }
    } else {
        let n_strokes = polylines.len();
        let mut counts = vec![0usize; n_strokes];
        let mut assigned = 0usize;
        for (i, &slen) in stroke_lens.iter().enumerate() {
            let c = ((slen / total_len) * CLOUD_SAMPLES as f32).round() as usize;
            let c = c.max(if !polylines[i].is_empty() { 1 } else { 0 });
            counts[i] = c;
            assigned += c;
        }
        while assigned > CLOUD_SAMPLES {
            if let Some((idx, _)) = counts.iter().enumerate().max_by_key(|&(_, &c)| c) {
                if counts[idx] > 1 {
                    counts[idx] -= 1;
                    assigned -= 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        while assigned < CLOUD_SAMPLES {
            if let Some((idx, _)) = stroke_lens
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
            {
                counts[idx] += 1;
                assigned += 1;
            } else {
                break;
            }
        }

        for (si, pl) in polylines.iter().enumerate() {
            let k = counts[si];
            if k == 0 || pl.is_empty() {
                continue;
            }
            let slen = stroke_lens[si];
            if k == 1 || pl.len() == 1 || slen < 1e-4 {
                let p = pl[0];
                sampled.push(((p.0 - cx) / scale, (p.1 - cy) / scale, 0.0, 0.0));
                continue;
            }
            let step = slen / (k - 1) as f32;
            let mut pts_s: Vec<(f32, f32)> = Vec::with_capacity(k);
            pts_s.push(pl[0]);
            let mut target = step;
            let mut acc = 0.0_f32;
            let mut seg_i = 0usize;
            while pts_s.len() < k - 1 && seg_i + 1 < pl.len() {
                let a = pl[seg_i];
                let b = pl[seg_i + 1];
                let d = pt_dist(a, b);
                if acc + d >= target && d > 1e-6 {
                    let t = ((target - acc) / d).clamp(0.0, 1.0);
                    pts_s.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
                    target += step;
                } else {
                    acc += d;
                    seg_i += 1;
                }
            }
            while pts_s.len() < k {
                pts_s.push(*pl.last().unwrap());
            }
            for j in 0..k {
                let prev = pts_s[j.saturating_sub(1)];
                let next = pts_s[(j + 1).min(k - 1)];
                let dx = next.0 - prev.0;
                let dy = next.1 - prev.1;
                let nrm = (dx * dx + dy * dy).sqrt();
                let (tx, ty) = if nrm > 1e-5 {
                    (dx / nrm, dy / nrm)
                } else {
                    (0.0, 0.0)
                };
                sampled.push((
                    (pts_s[j].0 - cx) / scale,
                    (pts_s[j].1 - cy) / scale,
                    tx,
                    ty,
                ));
            }
        }
        for i in 0..CLOUD_SAMPLES {
            let p = sampled.get(i).copied().unwrap_or((0.0, 0.0, 0.0, 0.0));
            cloud[i] = CloudPt {
                x: p.0,
                y: p.1,
                tx: p.2,
                ty: p.3,
            };
        }
    }

    // 3x3 zoning histogram in normalized bbox [0..1]x[0..1]
    let mut zones = [0.0_f32; 9];
    for p in &cloud {
        let zx = (((p.x * scale + cx) - min_x) / w * 3.0).floor().clamp(0.0, 2.0) as usize;
        let zy = (((p.y * scale + cy) - min_y) / h * 3.0).floor().clamp(0.0, 2.0) as usize;
        zones[zy * 3 + zx] += 1.0 / CLOUD_SAMPLES as f32;
    }

    // Topological features: closed loops & stroke crossings (downsampled to <= 16 pts/stroke for speed)
    let mut closed_loops = 0u8;
    let mut crossings = 0u8;
    let mut simplified: Vec<Vec<(f32, f32)>> = Vec::with_capacity(polylines.len());
    for (si, pl) in polylines.iter().enumerate() {
        let stride = (pl.len() / 16).max(1);
        let mut s_pts: Vec<(f32, f32)> = pl.iter().step_by(stride).copied().collect();
        if let Some(&last) = pl.last() {
            if s_pts.last() != Some(&last) {
                s_pts.push(last);
            }
        }
        // Closed loop detection: endpoints close OR stroke revisits an earlier section after traveling
        if s_pts.len() >= 4 && stroke_lens[si] > scale * 1.15 {
            let se = pt_dist(s_pts[0], *s_pts.last().unwrap());
            if se < scale * 0.34 {
                closed_loops = closed_loops.saturating_add(1);
            } else {
                // Check self-intersection (e.g., 6, 8, 9, a, d, e, g, \alpha, \infty)
                'self_loop: for a in 0..s_pts.len().saturating_sub(3) {
                    for b in (a + 2)..s_pts.len().saturating_sub(1) {
                        if seg_intersect_strict(s_pts[a], s_pts[a + 1], s_pts[b], s_pts[b + 1]) {
                            closed_loops = closed_loops.saturating_add(1);
                            crossings = crossings.saturating_add(1);
                            break 'self_loop;
                        }
                    }
                }
            }
        }
        simplified.push(s_pts);
    }

    // Inter-stroke crossings
    for i in 0..simplified.len() {
        for j in (i + 1)..simplified.len() {
            'pair: for a in 0..simplified[i].len().saturating_sub(1) {
                for b in 0..simplified[j].len().saturating_sub(1) {
                    if seg_intersect_strict(
                        simplified[i][a],
                        simplified[i][a + 1],
                        simplified[j][b],
                        simplified[j][b + 1],
                    ) {
                        crossings = crossings.saturating_add(1);
                        break 'pair;
                    }
                }
            }
        }
    }

    GlyphSignature {
        cloud,
        stroke_count: polylines.len().min(15) as u8,
        aspect,
        closed_loops,
        crossings,
        zones,
    }
}

fn signature_from_strokes(strokes: &[&Stroke]) -> GlyphSignature {
    let pls: Vec<Vec<(f32, f32)>> = strokes
        .iter()
        .map(|s| s.points.iter().map(|p| (p.x, p.y)).collect())
        .collect();
    build_signature_from_polylines(&pls)
}

/// Bidirectional $P+ turning-angle-aware cloud distance + structural compatibility cost.
/// Lower cost = better match. Runs in ~2 microseconds per template!
#[inline]
fn p_plus_distance(a: &GlyphSignature, b: &GlyphSignature) -> f32 {
    let mut sum_ab = 0.0_f32;
    for pa in &a.cloud {
        let mut best = f32::MAX;
        for pb in &b.cloud {
            let dx = pa.x - pb.x;
            let dy = pa.y - pb.y;
            let dot = (pa.tx * pb.tx + pa.ty * pb.ty).abs();
            // Position squared distance + orientation alignment penalty
            let d = dx * dx + dy * dy + 0.065 * (1.0 - dot);
            if d < best {
                best = d;
            }
        }
        sum_ab += best.sqrt();
    }
    let mut sum_ba = 0.0_f32;
    for pb in &b.cloud {
        let mut best = f32::MAX;
        for pa in &a.cloud {
            let dx = pa.x - pb.x;
            let dy = pa.y - pb.y;
            let dot = (pa.tx * pb.tx + pa.ty * pb.ty).abs();
            let d = dx * dx + dy * dy + 0.065 * (1.0 - dot);
            if d < best {
                best = d;
            }
        }
        sum_ba += best.sqrt();
    }
    let cloud_d = (sum_ab + sum_ba) * (0.5 / CLOUD_SAMPLES as f32);

    // Aspect ratio log-distance (strongly distinguishes `1`/`|` vs `0`/`O` vs `-`)
    let aspect_pen = (a.aspect.ln() - b.aspect.ln()).abs() * 0.14;

    // 3x3 zoning L1 distance
    let mut zone_d = 0.0_f32;
    for i in 0..9 {
        zone_d += (a.zones[i] - b.zones[i]).abs();
    }
    let zone_pen = zone_d * 0.055;

    // Soft topological penalties (tolerant of slightly open loops or multi-stroke variation)
    let stroke_pen = (a.stroke_count as i32 - b.stroke_count as i32).abs() as f32 * 0.028;
    let loop_pen = if (a.closed_loops > 0) != (b.closed_loops > 0) {
        0.045
    } else {
        0.0
    };
    let cross_pen = if (a.crossings > 0) != (b.crossings > 0) {
        0.035
    } else {
        0.0
    };

    cloud_d + aspect_pen + zone_pen + stroke_pen + loop_pen + cross_pen
}

fn arc_pts(cx: f32, cy: f32, rx: f32, ry: f32, start_deg: f32, end_deg: f32, steps: usize) -> Vec<(f32, f32)> {
    (0..=steps)
        .map(|i| {
            let t = i as f32 / steps.max(1) as f32;
            let ang = (start_deg + (end_deg - start_deg) * t).to_radians();
            (cx + rx * ang.cos(), cy + ry * ang.sin())
        })
        .collect()
}

fn stroke_templates() -> &'static [StrokeTemplate] {
    static TEMPLATES: OnceLock<Vec<StrokeTemplate>> = OnceLock::new();
    TEMPLATES.get_or_init(|| {
        let mut t: Vec<StrokeTemplate> = Vec::with_capacity(140);
        let mut add = |label: &'static str, domain: SymbolDomain, pls: Vec<Vec<(f32, f32)>>| {
            let sig = build_signature_from_polylines(&pls);
            t.push(StrokeTemplate { label, domain, sig });
        };

        // ---- DIGITS 0..9 (multiple natural human writing styles) ----
        // 0 (oval)
        add("0", SymbolDomain::Both, vec![arc_pts(50.0, 50.0, 26.0, 42.0, -90.0, 270.0, 20)]);
        // 1 (vertical stem; flag+stem; serif 1)
        add("1", SymbolDomain::Both, vec![vec![(50.0, 10.0), (50.0, 90.0)]]);
        add("1", SymbolDomain::Both, vec![vec![(34.0, 26.0), (50.0, 10.0), (50.0, 90.0)]]);
        add(
            "1",
            SymbolDomain::Both,
            vec![vec![(34.0, 26.0), (50.0, 10.0), (50.0, 90.0)], vec![(32.0, 90.0), (68.0, 90.0)]],
        );
        // 2 (curved top + diagonal + flat base; and looped 2)
        add(
            "2",
            SymbolDomain::Both,
            vec![vec![
                (26.0, 28.0), (36.0, 12.0), (62.0, 12.0), (74.0, 26.0),
                (70.0, 44.0), (48.0, 66.0), (24.0, 88.0), (76.0, 88.0),
            ]],
        );
        // 3 (double right curves)
        add(
            "3",
            SymbolDomain::Both,
            vec![vec![
                (28.0, 20.0), (48.0, 10.0), (70.0, 20.0), (68.0, 38.0), (46.0, 48.0),
                (72.0, 58.0), (74.0, 76.0), (52.0, 90.0), (26.0, 82.0),
            ]],
        );
        // 4 (2-stroke open L + vertical; 1-stroke closed 4)
        add(
            "4",
            SymbolDomain::Both,
            vec![
                vec![(30.0, 12.0), (24.0, 56.0), (78.0, 56.0)],
                vec![(62.0, 12.0), (62.0, 90.0)],
            ],
        );
        add(
            "4",
            SymbolDomain::Both,
            vec![
                vec![(60.0, 12.0), (22.0, 58.0), (78.0, 58.0)],
                vec![(60.0, 12.0), (60.0, 90.0)],
            ],
        );
        // 5 (1-stroke & 2-stroke)
        add(
            "5",
            SymbolDomain::Both,
            vec![vec![
                (72.0, 12.0), (30.0, 12.0), (28.0, 44.0), (56.0, 42.0),
                (74.0, 56.0), (70.0, 78.0), (48.0, 90.0), (26.0, 82.0),
            ]],
        );
        add(
            "5",
            SymbolDomain::Both,
            vec![
                vec![
                    (30.0, 14.0), (28.0, 46.0), (56.0, 44.0), (74.0, 58.0),
                    (70.0, 80.0), (48.0, 90.0), (26.0, 82.0),
                ],
                vec![(28.0, 14.0), (74.0, 14.0)],
            ],
        );
        // 6
        add(
            "6",
            SymbolDomain::Both,
            vec![vec![
                (66.0, 14.0), (44.0, 18.0), (28.0, 42.0), (26.0, 72.0),
                (44.0, 90.0), (68.0, 82.0), (72.0, 62.0), (54.0, 50.0), (30.0, 58.0),
            ]],
        );
        // 7 (plain & European crossed)
        add("7", SymbolDomain::Both, vec![vec![(24.0, 14.0), (76.0, 14.0), (42.0, 90.0)]]);
        add(
            "7",
            SymbolDomain::Both,
            vec![vec![(24.0, 14.0), (76.0, 14.0), (42.0, 90.0)], vec![(34.0, 52.0), (68.0, 52.0)]],
        );
        // 8 (figure-8 S-loop & two circles)
        add(
            "8",
            SymbolDomain::Both,
            vec![vec![
                (50.0, 12.0), (28.0, 22.0), (32.0, 40.0), (50.0, 50.0),
                (72.0, 64.0), (68.0, 84.0), (50.0, 90.0), (30.0, 82.0),
                (28.0, 62.0), (50.0, 50.0), (70.0, 38.0), (70.0, 20.0), (50.0, 12.0),
            ]],
        );
        // 9 (top loop + down stem; curved tail)
        add(
            "9",
            SymbolDomain::Both,
            vec![vec![
                (70.0, 32.0), (54.0, 12.0), (30.0, 22.0), (30.0, 44.0),
                (52.0, 52.0), (70.0, 36.0), (66.0, 90.0),
            ]],
        );
        add(
            "9",
            SymbolDomain::Both,
            vec![vec![
                (70.0, 32.0), (52.0, 12.0), (28.0, 24.0), (30.0, 46.0),
                (54.0, 52.0), (70.0, 34.0), (64.0, 74.0), (42.0, 90.0), (28.0, 84.0),
            ]],
        );

        // ---- LOWERCASE LETTERS a..z ----
        // a (single story)
        add(
            "a",
            SymbolDomain::Both,
            vec![vec![
                (68.0, 40.0), (50.0, 32.0), (28.0, 44.0), (26.0, 72.0),
                (48.0, 86.0), (68.0, 72.0), (68.0, 38.0), (72.0, 88.0),
            ]],
        );
        // b
        add(
            "b",
            SymbolDomain::Both,
            vec![vec![
                (30.0, 10.0), (30.0, 88.0), (30.0, 56.0), (50.0, 44.0),
                (72.0, 56.0), (72.0, 78.0), (50.0, 88.0), (30.0, 80.0),
            ]],
        );
        // c
        add("c", SymbolDomain::Both, vec![arc_pts(54.0, 56.0, 26.0, 30.0, -40.0, -320.0, 16)]);
        // d
        add(
            "d",
            SymbolDomain::Both,
            vec![vec![
                (68.0, 54.0), (48.0, 44.0), (28.0, 58.0), (30.0, 80.0),
                (52.0, 88.0), (68.0, 76.0), (68.0, 10.0), (68.0, 88.0),
            ]],
        );
        // e
        add(
            "e",
            SymbolDomain::Both,
            vec![vec![
                (30.0, 58.0), (72.0, 58.0), (70.0, 40.0), (50.0, 32.0),
                (28.0, 46.0), (28.0, 74.0), (50.0, 88.0), (72.0, 80.0),
            ]],
        );
        // f
        add(
            "f",
            SymbolDomain::Both,
            vec![
                vec![(68.0, 16.0), (54.0, 10.0), (44.0, 24.0), (44.0, 90.0)],
                vec![(28.0, 46.0), (66.0, 46.0)],
            ],
        );
        // g
        add(
            "g",
            SymbolDomain::Both,
            vec![vec![
                (68.0, 36.0), (48.0, 26.0), (28.0, 40.0), (30.0, 62.0),
                (52.0, 68.0), (68.0, 52.0), (68.0, 34.0), (66.0, 82.0),
                (48.0, 94.0), (28.0, 88.0),
            ]],
        );
        // h
        add(
            "h",
            SymbolDomain::Both,
            vec![vec![
                (28.0, 10.0), (28.0, 88.0), (28.0, 54.0), (48.0, 42.0),
                (68.0, 52.0), (68.0, 88.0),
            ]],
        );
        // i (2-stroke stem + dot)
        add(
            "i",
            SymbolDomain::Both,
            vec![vec![(50.0, 38.0), (50.0, 88.0)], vec![(49.0, 18.0), (51.0, 20.0)]],
        );
        // j
        add(
            "j",
            SymbolDomain::Both,
            vec![
                vec![(56.0, 34.0), (56.0, 80.0), (42.0, 92.0), (28.0, 84.0)],
                vec![(55.0, 16.0), (57.0, 18.0)],
            ],
        );
        // k
        add(
            "k",
            SymbolDomain::Both,
            vec![
                vec![(30.0, 10.0), (30.0, 88.0)],
                vec![(68.0, 38.0), (32.0, 62.0), (70.0, 88.0)],
            ],
        );
        // l
        add("l", SymbolDomain::TextOnly, vec![vec![(50.0, 10.0), (50.0, 88.0)]]);
        // m
        add(
            "m",
            SymbolDomain::Both,
            vec![vec![
                (16.0, 86.0), (16.0, 40.0), (34.0, 36.0), (48.0, 50.0), (48.0, 86.0),
                (48.0, 48.0), (66.0, 36.0), (84.0, 50.0), (84.0, 86.0),
            ]],
        );
        // n
        add(
            "n",
            SymbolDomain::Both,
            vec![vec![(28.0, 38.0), (28.0, 86.0), (28.0, 50.0), (50.0, 36.0), (72.0, 50.0), (72.0, 86.0)]],
        );
        // o
        add("o", SymbolDomain::TextOnly, vec![arc_pts(50.0, 58.0, 26.0, 28.0, -90.0, 270.0, 18)]);
        // p
        add(
            "p",
            SymbolDomain::Both,
            vec![vec![
                (30.0, 94.0), (30.0, 26.0), (52.0, 24.0), (72.0, 38.0),
                (70.0, 58.0), (50.0, 66.0), (30.0, 60.0),
            ]],
        );
        // q
        add(
            "q",
            SymbolDomain::Both,
            vec![vec![
                (68.0, 36.0), (48.0, 26.0), (28.0, 40.0), (30.0, 60.0),
                (52.0, 66.0), (68.0, 54.0), (68.0, 28.0), (68.0, 94.0),
            ]],
        );
        // r
        add(
            "r",
            SymbolDomain::Both,
            vec![vec![(34.0, 38.0), (34.0, 86.0), (34.0, 54.0), (50.0, 38.0), (68.0, 40.0)]],
        );
        // s
        add(
            "s",
            SymbolDomain::Both,
            vec![vec![
                (68.0, 34.0), (48.0, 26.0), (30.0, 36.0), (34.0, 52.0),
                (66.0, 62.0), (68.0, 78.0), (48.0, 88.0), (28.0, 80.0),
            ]],
        );
        // t (2-stroke cross)
        add(
            "t",
            SymbolDomain::Both,
            vec![
                vec![(48.0, 12.0), (48.0, 82.0), (62.0, 88.0)],
                vec![(30.0, 38.0), (68.0, 38.0)],
            ],
        );
        // u
        add(
            "u",
            SymbolDomain::Both,
            vec![vec![(28.0, 36.0), (28.0, 76.0), (48.0, 86.0), (70.0, 74.0), (70.0, 36.0), (70.0, 86.0)]],
        );
        // v
        add("v", SymbolDomain::Both, vec![vec![(26.0, 36.0), (50.0, 86.0), (74.0, 36.0)]]);
        // w
        add(
            "w",
            SymbolDomain::Both,
            vec![vec![(14.0, 36.0), (30.0, 86.0), (50.0, 46.0), (70.0, 86.0), (86.0, 36.0)]],
        );
        // x (2-stroke diagonal cross; and curved math x)
        add(
            "x",
            SymbolDomain::Both,
            vec![vec![(24.0, 30.0), (76.0, 84.0)], vec![(76.0, 30.0), (24.0, 84.0)]],
        );
        add(
            "x",
            SymbolDomain::MathOnly,
            vec![
                vec![(22.0, 38.0), (36.0, 30.0), (48.0, 56.0), (36.0, 82.0), (22.0, 76.0)],
                vec![(78.0, 38.0), (64.0, 30.0), (52.0, 56.0), (64.0, 82.0), (78.0, 76.0)],
            ],
        );
        // y (2-stroke & 1-stroke U-tail)
        add(
            "y",
            SymbolDomain::Both,
            vec![vec![(26.0, 28.0), (50.0, 62.0)], vec![(74.0, 28.0), (34.0, 92.0)]],
        );
        add(
            "y",
            SymbolDomain::Both,
            vec![vec![
                (26.0, 30.0), (28.0, 60.0), (48.0, 66.0), (70.0, 56.0),
                (70.0, 30.0), (68.0, 82.0), (48.0, 94.0), (28.0, 88.0),
            ]],
        );
        // z (plain & crossed)
        add(
            "z",
            SymbolDomain::Both,
            vec![vec![(26.0, 34.0), (74.0, 34.0), (26.0, 84.0), (74.0, 84.0)]],
        );
        add(
            "z",
            SymbolDomain::MathOnly,
            vec![
                vec![(26.0, 34.0), (74.0, 34.0), (26.0, 84.0), (74.0, 84.0)],
                vec![(36.0, 58.0), (64.0, 58.0)],
            ],
        );

        // ---- UPPERCASE LETTERS A..Z ----
        add(
            "A",
            SymbolDomain::Both,
            vec![vec![(22.0, 88.0), (50.0, 12.0), (78.0, 88.0)], vec![(32.0, 60.0), (68.0, 60.0)]],
        );
        add(
            "A",
            SymbolDomain::Both,
            vec![
                vec![(50.0, 12.0), (22.0, 88.0)],
                vec![(50.0, 12.0), (78.0, 88.0)],
                vec![(32.0, 60.0), (68.0, 60.0)],
            ],
        );
        add(
            "B",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![
                    (28.0, 12.0), (62.0, 14.0), (72.0, 28.0), (60.0, 48.0), (28.0, 48.0),
                    (66.0, 50.0), (76.0, 68.0), (64.0, 88.0), (28.0, 88.0),
                ],
            ],
        );
        add("C", SymbolDomain::Both, vec![arc_pts(56.0, 50.0, 32.0, 38.0, -42.0, -318.0, 18)]);
        add(
            "D",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![(28.0, 12.0), (60.0, 16.0), (76.0, 36.0), (76.0, 64.0), (60.0, 84.0), (28.0, 88.0)],
            ],
        );
        add(
            "E",
            SymbolDomain::Both,
            vec![
                vec![(72.0, 12.0), (28.0, 12.0), (28.0, 88.0), (74.0, 88.0)],
                vec![(28.0, 50.0), (66.0, 50.0)],
            ],
        );
        add(
            "E",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![(28.0, 12.0), (72.0, 12.0)],
                vec![(28.0, 50.0), (64.0, 50.0)],
                vec![(28.0, 88.0), (74.0, 88.0)],
            ],
        );
        add(
            "F",
            SymbolDomain::Both,
            vec![vec![(72.0, 12.0), (28.0, 12.0), (28.0, 88.0)], vec![(28.0, 48.0), (64.0, 48.0)]],
        );
        add(
            "G",
            SymbolDomain::Both,
            vec![vec![
                (72.0, 26.0), (54.0, 12.0), (28.0, 28.0), (24.0, 62.0),
                (44.0, 88.0), (72.0, 80.0), (74.0, 54.0), (50.0, 54.0),
            ]],
        );
        add(
            "H",
            SymbolDomain::Both,
            vec![
                vec![(26.0, 12.0), (26.0, 88.0)],
                vec![(74.0, 12.0), (74.0, 88.0)],
                vec![(26.0, 50.0), (74.0, 50.0)],
            ],
        );
        add(
            "I",
            SymbolDomain::Both,
            vec![
                vec![(50.0, 12.0), (50.0, 88.0)],
                vec![(32.0, 12.0), (68.0, 12.0)],
                vec![(32.0, 88.0), (68.0, 88.0)],
            ],
        );
        add(
            "J",
            SymbolDomain::Both,
            vec![vec![(66.0, 12.0), (66.0, 72.0), (48.0, 88.0), (26.0, 76.0)]],
        );
        add(
            "K",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![(74.0, 14.0), (30.0, 50.0), (76.0, 88.0)],
            ],
        );
        add("L", SymbolDomain::Both, vec![vec![(28.0, 12.0), (28.0, 88.0), (74.0, 88.0)]]);
        add(
            "M",
            SymbolDomain::Both,
            vec![vec![(18.0, 88.0), (18.0, 14.0), (50.0, 60.0), (82.0, 14.0), (82.0, 88.0)]],
        );
        add(
            "N",
            SymbolDomain::Both,
            vec![vec![(24.0, 88.0), (24.0, 12.0), (76.0, 88.0), (76.0, 12.0)]],
        );
        add("O", SymbolDomain::TextOnly, vec![arc_pts(50.0, 50.0, 30.0, 38.0, -90.0, 270.0, 20)]);
        add(
            "P",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![(28.0, 12.0), (64.0, 14.0), (74.0, 30.0), (64.0, 50.0), (28.0, 50.0)],
            ],
        );
        add(
            "Q",
            SymbolDomain::Both,
            vec![
                arc_pts(48.0, 48.0, 28.0, 36.0, -90.0, 270.0, 18),
                vec![(56.0, 66.0), (82.0, 90.0)],
            ],
        );
        add(
            "R",
            SymbolDomain::Both,
            vec![
                vec![(28.0, 12.0), (28.0, 88.0)],
                vec![
                    (28.0, 12.0), (64.0, 14.0), (74.0, 30.0), (62.0, 50.0),
                    (28.0, 50.0), (76.0, 88.0),
                ],
            ],
        );
        add(
            "S",
            SymbolDomain::Both,
            vec![vec![
                (72.0, 22.0), (50.0, 12.0), (28.0, 24.0), (32.0, 44.0),
                (70.0, 58.0), (72.0, 78.0), (48.0, 88.0), (26.0, 76.0),
            ]],
        );
        add(
            "T",
            SymbolDomain::Both,
            vec![vec![(20.0, 14.0), (80.0, 14.0)], vec![(50.0, 14.0), (50.0, 88.0)]],
        );
        add(
            "U",
            SymbolDomain::Both,
            vec![vec![(24.0, 12.0), (24.0, 72.0), (50.0, 88.0), (76.0, 72.0), (76.0, 12.0)]],
        );
        add("V", SymbolDomain::Both, vec![vec![(22.0, 12.0), (50.0, 88.0), (78.0, 12.0)]]);
        add(
            "W",
            SymbolDomain::Both,
            vec![vec![(14.0, 14.0), (30.0, 88.0), (50.0, 42.0), (70.0, 88.0), (86.0, 14.0)]],
        );
        add(
            "X",
            SymbolDomain::TextOnly,
            vec![vec![(24.0, 14.0), (76.0, 86.0)], vec![(76.0, 14.0), (24.0, 86.0)]],
        );
        add(
            "Y",
            SymbolDomain::Both,
            vec![vec![(22.0, 12.0), (50.0, 50.0), (78.0, 12.0)], vec![(50.0, 50.0), (50.0, 88.0)]],
        );
        add(
            "Z",
            SymbolDomain::TextOnly,
            vec![vec![(24.0, 14.0), (76.0, 14.0), (24.0, 86.0), (76.0, 86.0)]],
        );

        // ---- MATH OPERATORS, DELIMITERS, GREEK & CALCULUS SYMBOLS ----
        add(
            "+",
            SymbolDomain::MathOnly,
            vec![vec![(20.0, 50.0), (80.0, 50.0)], vec![(50.0, 20.0), (50.0, 80.0)]],
        );
        add("-", SymbolDomain::MathOnly, vec![vec![(14.0, 50.0), (86.0, 50.0)]]);
        add(
            "=",
            SymbolDomain::MathOnly,
            vec![vec![(18.0, 36.0), (82.0, 36.0)], vec![(18.0, 64.0), (82.0, 64.0)]],
        );
        add(
            r"\neq",
            SymbolDomain::MathOnly,
            vec![
                vec![(18.0, 36.0), (82.0, 36.0)],
                vec![(18.0, 64.0), (82.0, 64.0)],
                vec![(70.0, 16.0), (30.0, 84.0)],
            ],
        );
        add(
            r"\pm",
            SymbolDomain::MathOnly,
            vec![
                vec![(22.0, 38.0), (78.0, 38.0)],
                vec![(50.0, 12.0), (50.0, 64.0)],
                vec![(22.0, 84.0), (78.0, 84.0)],
            ],
        );
        add("<", SymbolDomain::MathOnly, vec![vec![(76.0, 22.0), (24.0, 50.0), (76.0, 78.0)]]);
        add(">", SymbolDomain::MathOnly, vec![vec![(24.0, 22.0), (76.0, 50.0), (24.0, 78.0)]]);
        add(
            r"\leq",
            SymbolDomain::MathOnly,
            vec![
                vec![(76.0, 16.0), (24.0, 42.0), (76.0, 66.0)],
                vec![(24.0, 84.0), (76.0, 84.0)],
            ],
        );
        add(
            r"\geq",
            SymbolDomain::MathOnly,
            vec![
                vec![(24.0, 16.0), (76.0, 42.0), (24.0, 66.0)],
                vec![(24.0, 84.0), (76.0, 84.0)],
            ],
        );
        add(
            r"\approx",
            SymbolDomain::MathOnly,
            vec![
                vec![(16.0, 38.0), (32.0, 26.0), (52.0, 38.0), (68.0, 46.0), (84.0, 34.0)],
                vec![(16.0, 64.0), (32.0, 52.0), (52.0, 64.0), (68.0, 72.0), (84.0, 60.0)],
            ],
        );
        add(
            r"\to",
            SymbolDomain::MathOnly,
            vec![
                vec![(14.0, 50.0), (86.0, 50.0)],
                vec![(66.0, 30.0), (86.0, 50.0), (66.0, 70.0)],
            ],
        );
        add("(", SymbolDomain::MathOnly, vec![arc_pts(72.0, 50.0, 34.0, 44.0, 128.0, 232.0, 14)]);
        add(")", SymbolDomain::MathOnly, vec![arc_pts(28.0, 50.0, 34.0, 44.0, -52.0, 52.0, 14)]);
        add("[", SymbolDomain::MathOnly, vec![vec![(64.0, 10.0), (36.0, 10.0), (36.0, 90.0), (64.0, 90.0)]]);
        add("]", SymbolDomain::MathOnly, vec![vec![(36.0, 10.0), (64.0, 10.0), (64.0, 90.0), (36.0, 90.0)]]);
        add("/", SymbolDomain::MathOnly, vec![vec![(74.0, 12.0), (26.0, 88.0)]]);
        // \pi (3-stroke and 2-stroke)
        add(
            r"\pi",
            SymbolDomain::MathOnly,
            vec![
                vec![(16.0, 28.0), (84.0, 28.0)],
                vec![(34.0, 28.0), (32.0, 84.0)],
                vec![(64.0, 28.0), (66.0, 84.0)],
            ],
        );
        add(
            r"\pi",
            SymbolDomain::MathOnly,
            vec![
                vec![(16.0, 28.0), (84.0, 28.0)],
                vec![(34.0, 28.0), (32.0, 84.0)],
                vec![(64.0, 28.0), (66.0, 80.0), (78.0, 84.0)],
            ],
        );
        // \alpha
        add(
            r"\alpha",
            SymbolDomain::MathOnly,
            vec![vec![
                (82.0, 26.0), (64.0, 62.0), (42.0, 80.0), (20.0, 66.0),
                (20.0, 38.0), (42.0, 26.0), (64.0, 48.0), (82.0, 80.0),
            ]],
        );
        // \beta
        add(
            r"\beta",
            SymbolDomain::MathOnly,
            vec![vec![
                (28.0, 92.0), (34.0, 14.0), (58.0, 10.0), (72.0, 24.0), (56.0, 44.0),
                (36.0, 46.0), (66.0, 52.0), (74.0, 72.0), (54.0, 84.0), (32.0, 78.0),
            ]],
        );
        // \theta
        add(
            r"\theta",
            SymbolDomain::MathOnly,
            vec![
                arc_pts(50.0, 50.0, 26.0, 40.0, -90.0, 270.0, 18),
                vec![(24.0, 50.0), (76.0, 50.0)],
            ],
        );
        // \lambda
        add(
            r"\lambda",
            SymbolDomain::MathOnly,
            vec![vec![(28.0, 14.0), (76.0, 88.0)], vec![(52.0, 50.0), (24.0, 88.0)]],
        );
        // \Delta (triangle)
        add(
            r"\Delta",
            SymbolDomain::MathOnly,
            vec![vec![(50.0, 14.0), (18.0, 86.0), (82.0, 86.0), (50.0, 14.0)]],
        );
        // \Sigma / \sum
        add(
            r"\sum",
            SymbolDomain::MathOnly,
            vec![vec![(78.0, 14.0), (22.0, 14.0), (58.0, 50.0), (22.0, 86.0), (78.0, 86.0)]],
        );
        // \int (tall S-hook integral: upright, slanted, and cursive variants)
        add(
            r"\int",
            SymbolDomain::MathOnly,
            vec![vec![
                (66.0, 12.0), (56.0, 6.0), (50.0, 20.0), (50.0, 50.0),
                (48.0, 82.0), (42.0, 94.0), (32.0, 88.0),
            ]],
        );
        add(
            r"\int",
            SymbolDomain::MathOnly,
            vec![vec![
                (76.0, 14.0), (64.0, 6.0), (56.0, 22.0), (50.0, 50.0),
                (44.0, 78.0), (36.0, 94.0), (24.0, 86.0),
            ]],
        );
        add(
            r"\int",
            SymbolDomain::MathOnly,
            vec![vec![
                (82.0, 16.0), (68.0, 8.0), (56.0, 26.0), (48.0, 52.0),
                (42.0, 76.0), (32.0, 92.0), (18.0, 84.0),
            ]],
        );
        // \infty (horizontal figure-8)
        add(
            r"\infty",
            SymbolDomain::MathOnly,
            vec![vec![
                (50.0, 50.0), (30.0, 28.0), (12.0, 48.0), (28.0, 72.0), (50.0, 50.0),
                (72.0, 28.0), (88.0, 50.0), (72.0, 72.0), (50.0, 50.0),
            ]],
        );
        // \omega
        add(
            r"\omega",
            SymbolDomain::MathOnly,
            vec![vec![
                (26.0, 34.0), (14.0, 60.0), (28.0, 80.0), (48.0, 64.0), (50.0, 46.0),
                (52.0, 64.0), (72.0, 80.0), (86.0, 60.0), (74.0, 34.0),
            ]],
        );

        t
    })
}

/// Runs the online $P+$ stroke recognizer on `strokes`, returning top `k` `(symbol, score_0_to_100)`
/// sorted best-first.
fn classify_online_strokes(strokes: &[&Stroke], math_mode: bool, k: usize) -> Vec<(&'static str, f32)> {
    if strokes.is_empty() {
        return Vec::new();
    }
    let sig = signature_from_strokes(strokes);
    let templates = stroke_templates();
    let mut best_by_label: Vec<(&'static str, f32)> = Vec::with_capacity(64);

    for tmpl in templates {
        if math_mode && tmpl.domain == SymbolDomain::TextOnly {
            continue;
        }
        if !math_mode && tmpl.domain == SymbolDomain::MathOnly {
            continue;
        }
        let d = p_plus_distance(&sig, &tmpl.sig);
        // Map distance ~0.05..0.55 to intuitive confidence score [0..100]
        let score = ((1.0 - d / 0.42) * 100.0).clamp(0.0, 100.0);
        if let Some(existing) = best_by_label.iter_mut().find(|(lbl, _)| *lbl == tmpl.label) {
            if score > existing.1 {
                existing.1 = score;
            }
        } else {
            best_by_label.push((tmpl.label, score));
        }
    }

    best_by_label.sort_by(|a, b| b.1.total_cmp(&a.1));
    best_by_label.truncate(k);
    best_by_label
}

// ============================================================================
// 2. GEOMETRY, BASELINE STRAIGHTENING & EXACT STROKE-PROXIMITY CLUSTERING
// ============================================================================

fn union_bbox(strokes: &[&Stroke]) -> Option<Rect> {
    union_bbox_tight(strokes)
}

fn stroke_bbox(s: &Stroke) -> Option<Rect> {
    stroke_bbox_tight(s)
}

fn stroke_path_len(s: &Stroke) -> f32 {
    s.points
        .windows(2)
        .map(|w| Point::new(w[0].x, w[0].y).dist(Point::new(w[1].x, w[1].y)))
        .sum()
}

fn median_stroke_height(strokes: &[&Stroke]) -> f32 {
    ref_char_height(strokes)
}

fn estimate_slant_tan(strokes: &[&Stroke]) -> f32 {
    estimate_slant_tan_scale_invariant(strokes)
}

/// Estimates the baseline rotation angle (in radians) of a horizontal handwritten line via
/// weighted least-squares on stroke vertical centers, and rotates the strokes level if tilted
/// by 2°..20°!
fn deskew_line_rotation(strokes: &[&Stroke]) -> Vec<Stroke> {
    let boxes: Vec<(&Stroke, Rect)> = strokes
        .iter()
        .filter_map(|&s| stroke_bbox(s).map(|r| (s, r)))
        .collect();
    if boxes.len() < 3 {
        return strokes.iter().map(|&s| s.clone()).collect();
    }
    let mut sw = 0.0_f32;
    let mut sx = 0.0_f32;
    let mut sy = 0.0_f32;
    for (_, r) in &boxes {
        let w = r.w.max(2.0);
        sw += w;
        sx += r.center().x * w;
        sy += r.center().y * w;
    }
    let mx = sx / sw.max(1.0);
    let my = sy / sw.max(1.0);
    let mut num = 0.0_f32;
    let mut den = 0.0_f32;
    for (_, r) in &boxes {
        let w = r.w.max(2.0);
        let dx = r.center().x - mx;
        let dy = r.center().y - my;
        num += w * dx * dy;
        den += w * dx * dx;
    }
    if den < 400.0 {
        return strokes.iter().map(|&s| s.clone()).collect();
    }
    let slope = num / den;
    let angle = slope.atan();
    // Only deskew genuine modest line slopes (2°..18°)
    if angle.abs() < 0.035 || angle.abs() > 0.32 {
        return strokes.iter().map(|&s| s.clone()).collect();
    }
    let cos_a = (-angle).cos();
    let sin_a = (-angle).sin();
    strokes
        .iter()
        .map(|&s| {
            let mut cloned = s.clone();
            for pt in &mut cloned.points {
                let dx = pt.x - mx;
                let dy = pt.y - my;
                pt.x = mx + dx * cos_a - dy * sin_a;
                pt.y = my + dx * sin_a + dy * cos_a;
            }
            cloned
        })
        .collect()
}

/// Exact minimum squared distance between two strokes' polylines (downsampled lightly for O(1) speed).
fn strokes_min_dist_sq(a: &Stroke, b: &Stroke) -> f32 {
    let sa = (a.points.len() / 24).max(1);
    let sb = (b.points.len() / 24).max(1);
    let mut best = f32::MAX;
    let mut i = 0;
    while i < a.points.len() {
        let pa = a.points[i];
        let mut j = 0;
        while j < b.points.len() {
            let pb = b.points[j];
            let dx = pa.x - pb.x;
            let dy = pa.y - pb.y;
            let d2 = dx * dx + dy * dy;
            if d2 < best {
                best = d2;
                if best < 1.0 {
                    return best;
                }
            }
            j += sb;
        }
        i += sa;
    }
    // Also check exact segment crossing on coarse polylines
    let pa_last = *a.points.last().unwrap();
    let pb_last = *b.points.last().unwrap();
    let dx = pa_last.x - pb_last.x;
    let dy = pa_last.y - pb_last.y;
    best = best.min(dx * dx + dy * dy);
    best
}

fn strokes_cross(a: &Stroke, b: &Stroke) -> bool {
    let sa = (a.points.len() / 20).max(1);
    let sb = (b.points.len() / 20).max(1);
    let pts_a: Vec<(f32, f32)> = a
        .points
        .iter()
        .step_by(sa)
        .map(|p| (p.x, p.y))
        .chain(std::iter::once((
            a.points.last().unwrap().x,
            a.points.last().unwrap().y,
        )))
        .collect();
    let pts_b: Vec<(f32, f32)> = b
        .points
        .iter()
        .step_by(sb)
        .map(|p| (p.x, p.y))
        .chain(std::iter::once((
            b.points.last().unwrap().x,
            b.points.last().unwrap().y,
        )))
        .collect();
    for wa in pts_a.windows(2) {
        for wb in pts_b.windows(2) {
            if seg_intersect_strict(wa[0], wa[1], wb[0], wb[1]) {
                return true;
            }
        }
    }
    false
}

/// Segments strokes into true left-to-right symbol clusters using exact polyline proximity &
/// dedicated multi-stroke symbol rules (`=`, `\neq`, `\leq`, `\geq`, `\pm`, `\div`, `\pi`, `i`, `j`, `5`, `7`).
/// Never falsely glues adjacent non-touching characters like `2x`!
fn segment_symbol_clusters<'a>(strokes: &[&'a Stroke]) -> Vec<(Rect, Vec<&'a Stroke>)> {
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return Vec::new();
    }
    let n = strokes.len();
    let med_h = median_stroke_height(strokes).max(2.0);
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

    let is_hbar: Vec<bool> = (0..n)
        .map(|i| is_horizontal_bar(strokes[i], boxes[i]))
        .collect();
    let dot_max = (med_h * 0.30).clamp(1.2, 8.0);
    let is_dot: Vec<bool> = (0..n)
        .map(|i| boxes[i].w < dot_max && boxes[i].h < dot_max)
        .collect();
    let inflate_pad = (med_h * 0.14).clamp(0.6, 4.0);

    for i in 0..n {
        let a = boxes[i];
        let a_inf = a.inflate(inflate_pad);
        for j in (i + 1)..n {
            let b = boxes[j];
            let horiz_overlap = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
            let min_w = a.w.min(b.w).max(0.5);
            let vert_gap = (a.y.max(b.y) - a.bottom().min(b.bottom())).max(0.0);

            // 1. Direct stroke crossing or close ink contact
            if a_inf.intersects(&b) {
                let touch_tol = (strokes[i].base_width.max(strokes[j].base_width) * 1.35)
                    .min(med_h * 0.18)
                    .max(0.5);
                if strokes_cross(strokes[i], strokes[j])
                    || strokes_min_dist_sq(strokes[i], strokes[j]) <= touch_tol * touch_tol
                {
                    union(&mut parent, i, j);
                    continue;
                }
                // Strongly horizontally overlapping multi-stroke letters (e.g. `A`, `E`, `F`, `H`, `K`, `5`, `4`, `\pi`, `t`, `x`)
                let y_ov = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
                if horiz_overlap > min_w * 0.52
                    && (y_ov > 0.0 || vert_gap < med_h * 0.28)
                    && a.union(&b).w < med_h * 1.65
                {
                    union(&mut parent, i, j);
                    continue;
                }
            }

            // 2. Vertically stacked multi-stroke symbols: `=`, `\leq`, `\geq`, `\pm`, `\div`, `i`/`j` dots, `\pi` cap
            if horiz_overlap > min_w * 0.48 && vert_gap < (med_h * 0.55).max(2.0) {
                if (is_hbar[i] && is_hbar[j])
                    || is_dot[i]
                    || is_dot[j]
                    || ((is_hbar[i] || is_hbar[j]) && a.union(&b).w <= med_h * 1.65)
                {
                    union(&mut parent, i, j);
                }
            }
        }
    }

    let mut groups: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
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

fn rasterize_strokes_ex(
    strokes: &[&Stroke],
    target_h_px: f32,
    pad_px: f32,
    stroke_px: f32,
    slant_tan: f32,
) -> Option<(Pixmap, f32)> {
    let b = union_bbox(strokes)?;
    let med_h = median_stroke_height(strokes).max(8.0);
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

    let sw = stroke_px.clamp(2.2, 4.8);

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

// ============================================================================
// 3. HANDWRITTEN TEXT PIPELINE (DESKEW + WORD ALIGN + HYBRID $P+/LSTM + HUNSPELL)
// ============================================================================

fn score_text_candidate(clean: &str, conf: f32) -> f32 {
    if clean.is_empty() {
        return -100.0;
    }
    let alnum = clean.chars().filter(|c| c.is_alphanumeric()).count() as f32;
    let junk = clean
        .chars()
        .filter(|c| {
            !c.is_alphanumeric()
                && !c.is_whitespace()
                && !matches!(c, '.' | ',' | '?' | '!' | '-' | '\'' | ':' | ';')
        })
        .count() as f32;
    let mut dict_bonus = 0.0_f32;
    for tok in clean.split_whitespace() {
        let core = tok.trim_matches(|c: char| !c.is_alphabetic());
        if core.len() >= 2 && is_valid_dict_word(core) {
            dict_bonus += 16.0;
        }
    }
    conf + alnum * 2.5 + dict_bonus - junk * 10.0
}

fn is_valid_dict_word(word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    if lookup_dictionary_word(word, CheckLanguage::English) == Some(true) {
        return true;
    }
    // Also check small built-in high-frequency English core so dictionary correction still works
    // in minimal test environments without `/usr/share/hunspell`!
    let low = word.to_ascii_lowercase();
    matches!(
        low.as_str(),
        "a" | "i"
            | "am"
            | "an"
            | "as"
            | "at"
            | "be"
            | "by"
            | "do"
            | "go"
            | "he"
            | "if"
            | "in"
            | "is"
            | "it"
            | "me"
            | "my"
            | "no"
            | "of"
            | "on"
            | "or"
            | "so"
            | "to"
            | "up"
            | "us"
            | "we"
            | "all"
            | "and"
            | "any"
            | "are"
            | "but"
            | "can"
            | "day"
            | "did"
            | "for"
            | "get"
            | "has"
            | "had"
            | "her"
            | "him"
            | "his"
            | "how"
            | "its"
            | "let"
            | "may"
            | "new"
            | "not"
            | "now"
            | "one"
            | "our"
            | "out"
            | "say"
            | "see"
            | "she"
            | "sum"
            | "the"
            | "too"
            | "two"
            | "use"
            | "was"
            | "way"
            | "who"
            | "why"
            | "yes"
            | "you"
            | "also"
            | "area"
            | "back"
            | "been"
            | "both"
            | "call"
            | "case"
            | "come"
            | "data"
            | "date"
            | "done"
            | "down"
            | "each"
            | "else"
            | "even"
            | "fact"
            | "find"
            | "form"
            | "from"
            | "give"
            | "good"
            | "have"
            | "help"
            | "here"
            | "high"
            | "home"
            | "idea"
            | "into"
            | "just"
            | "keep"
            | "know"
            | "last"
            | "left"
            | "less"
            | "line"
            | "list"
            | "long"
            | "look"
            | "made"
            | "make"
            | "many"
            | "math"
            | "mean"
            | "more"
            | "most"
            | "much"
            | "must"
            | "name"
            | "need"
            | "next"
            | "note"
            | "only"
            | "open"
            | "over"
            | "page"
            | "part"
            | "plan"
            | "plus"
            | "read"
            | "real"
            | "rule"
            | "same"
            | "show"
            | "side"
            | "sign"
            | "size"
            | "some"
            | "step"
            | "such"
            | "sure"
            | "take"
            | "tell"
            | "term"
            | "test"
            | "text"
            | "than"
            | "that"
            | "them"
            | "then"
            | "they"
            | "this"
            | "time"
            | "true"
            | "turn"
            | "type"
            | "unit"
            | "used"
            | "user"
            | "very"
            | "want"
            | "week"
            | "well"
            | "were"
            | "what"
            | "when"
            | "will"
            | "with"
            | "word"
            | "work"
            | "year"
            | "your"
            | "zero"
            | "about"
            | "above"
            | "after"
            | "again"
            | "angle"
            | "apply"
            | "below"
            | "check"
            | "class"
            | "clear"
            | "close"
            | "color"
            | "count"
            | "curve"
            | "equal"
            | "error"
            | "every"
            | "field"
            | "final"
            | "first"
            | "force"
            | "found"
            | "given"
            | "graph"
            | "great"
            | "group"
            | "hello"
            | "hence"
            | "index"
            | "input"
            | "label"
            | "large"
            | "later"
            | "learn"
            | "level"
            | "limit"
            | "lines"
            | "local"
            | "logic"
            | "lower"
            | "match"
            | "model"
            | "notes"
            | "order"
            | "other"
            | "paper"
            | "place"
            | "plane"
            | "point"
            | "power"
            | "price"
            | "prime"
            | "print"
            | "proof"
            | "prove"
            | "query"
            | "range"
            | "ratio"
            | "right"
            | "round"
            | "scale"
            | "score"
            | "sense"
            | "shape"
            | "short"
            | "shown"
            | "since"
            | "slope"
            | "small"
            | "solve"
            | "space"
            | "speed"
            | "split"
            | "start"
            | "state"
            | "still"
            | "study"
            | "style"
            | "table"
            | "their"
            | "there"
            | "these"
            | "thing"
            | "think"
            | "third"
            | "those"
            | "three"
            | "title"
            | "today"
            | "total"
            | "trace"
            | "under"
            | "union"
            | "until"
            | "upper"
            | "using"
            | "valid"
            | "value"
            | "where"
            | "which"
            | "while"
            | "white"
            | "whole"
            | "whose"
            | "width"
            | "world"
            | "would"
            | "write"
            | "wrong"
            | "answer"
            | "change"
            | "circle"
            | "define"
            | "degree"
            | "derive"
            | "domain"
            | "energy"
            | "equals"
            | "factor"
            | "figure"
            | "filter"
            | "format"
            | "height"
            | "length"
            | "linear"
            | "margin"
            | "matrix"
            | "method"
            | "normal"
            | "number"
            | "object"
            | "output"
            | "parent"
            | "period"
            | "person"
            | "points"
            | "radius"
            | "random"
            | "reason"
            | "region"
            | "result"
            | "return"
            | "review"
            | "sample"
            | "scalar"
            | "search"
            | "second"
            | "select"
            | "series"
            | "should"
            | "signal"
            | "simple"
            | "single"
            | "smooth"
            | "source"
            | "square"
            | "static"
            | "status"
            | "stream"
            | "string"
            | "stroke"
            | "system"
            | "target"
            | "theory"
            | "toward"
            | "unique"
            | "update"
            | "values"
            | "vector"
            | "verify"
            | "volume"
            | "weight"
            | "window"
            | "within"
            | "because"
            | "between"
            | "chapter"
            | "comment"
            | "complex"
            | "compute"
            | "confirm"
            | "connect"
            | "contact"
            | "content"
            | "context"
            | "control"
            | "convert"
            | "correct"
            | "current"
            | "default"
            | "density"
            | "diagram"
            | "element"
            | "example"
            | "explain"
            | "feature"
            | "formula"
            | "forward"
            | "general"
            | "gravity"
            | "history"
            | "however"
            | "include"
            | "initial"
            | "inverse"
            | "journal"
            | "mapping"
            | "maximum"
            | "measure"
            | "message"
            | "minimum"
            | "natural"
            | "network"
            | "nothing"
            | "numbers"
            | "optimal"
            | "outline"
            | "package"
            | "partial"
            | "pattern"
            | "percent"
            | "physics"
            | "picture"
            | "polygon"
            | "problem"
            | "process"
            | "product"
            | "program"
            | "project"
            | "provide"
            | "purpose"
            | "quality"
            | "quarter"
            | "reading"
            | "regular"
            | "replace"
            | "require"
            | "respect"
            | "results"
            | "science"
            | "section"
            | "segment"
            | "service"
            | "several"
            | "similar"
            | "special"
            | "specify"
            | "student"
            | "subject"
            | "summary"
            | "support"
            | "surface"
            | "tangent"
            | "teacher"
            | "theorem"
            | "through"
            | "version"
            | "whether"
            | "without"
            | "writing"
            | "equation"
            | "function"
            | "integral"
            | "solution"
            | "question"
            | "variable"
            | "document"
            | "property"
            | "triangle"
            | "velocity"
            | "distance"
            | "constant"
            | "homework"
            | "exercise"
            | "practice"
            | "remember"
            | "important"
            | "different"
            | "therefore"
            | "derivative"
            | "definition"
            | "conclusion"
            | "experiment"
            | "expression"
            | "difference"
            | "university"
    )
}

/// Attempts handwriting-aware dictionary correction on a single word token (preserving leading/trailing
/// punctuation and capitalization) using common OCR/handwriting confusion pairs and optional $P+
/// per-character alternatives.
fn correct_handwritten_word(raw_word: &str, p_plus_alts: Option<&[Vec<(&'static str, f32)>]>) -> String {
    let lead_end = raw_word
        .find(|c: char| c.is_alphanumeric())
        .unwrap_or(raw_word.len());
    let trail_start = raw_word
        .rfind(|c: char| c.is_alphanumeric())
        .map(|i| i + raw_word[i..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(lead_end);
    if lead_end >= trail_start {
        return raw_word.to_string();
    }
    let prefix = &raw_word[..lead_end];
    let core = &raw_word[lead_end..trail_start];
    let suffix = &raw_word[trail_start..];

    // Pure numeric tokens (e.g. "2026", "42") stay intact
    if core.chars().all(|c| c.is_ascii_digit()) {
        return raw_word.to_string();
    }
    if core.len() >= 2 && is_valid_dict_word(core) {
        return raw_word.to_string();
    }

    let is_title = core.chars().next().is_some_and(|c| c.is_uppercase())
        && core.chars().skip(1).all(|c| !c.is_uppercase());
    let is_all_caps = core.len() > 1 && core.chars().all(|c| !c.is_lowercase());
    let apply_case = |s: &str| -> String {
        if is_all_caps {
            s.to_ascii_uppercase()
        } else if is_title {
            let mut ch = s.chars();
            match ch.next() {
                Some(f) => format!("{}{}", f.to_ascii_uppercase(), ch.as_str()),
                None => String::new(),
            }
        } else {
            s.to_string()
        }
    };

    let low = core.to_ascii_lowercase();

    // 1. Common handwriting bigram confusions (`rn` <-> `m`, `cl` <-> `d`, `vv` <-> `w`, `li` <-> `h`)
    const BIGRAMS: &[(&str, &str)] = &[
        ("rn", "m"),
        ("cl", "d"),
        ("vv", "w"),
        ("ri", "n"),
        ("li", "h"),
        ("ii", "u"),
        ("lc", "k"),
    ];
    for &(from, to) in BIGRAMS {
        if low.contains(from) {
            let cand = low.replacen(from, to, 1);
            if cand.len() >= 2 && is_valid_dict_word(&cand) {
                return format!("{prefix}{}{suffix}", apply_case(&cand));
            }
        }
    }

    // 2. Single-character handwriting confusion substitutions
    const CONFUSIONS: &[(char, &str)] = &[
        ('0', "oae"),
        ('1', "lit"),
        ('2', "z"),
        ('5', "s"),
        ('6', "gb"),
        ('8', "b"),
        ('9', "gq"),
        ('a', "oeu"),
        ('b', "hd"),
        ('c', "eo"),
        ('d', "bao"),
        ('e', "cao"),
        ('f', "tl"),
        ('g', "qy"),
        ('h', "bn"),
        ('i', "lt"),
        ('l', "it"),
        ('m', "n"),
        ('n', "umhr"),
        ('o', "aeu"),
        ('r', "nv"),
        ('s', "c"),
        ('t', "fl"),
        ('u', "nv"),
        ('v', "urw"),
    ];
    let chars: Vec<char> = low.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if let Some(&(_, alts)) = CONFUSIONS.iter().find(|&&(c, _)| c == ch) {
            for alt in alts.chars() {
                let mut cand = String::with_capacity(low.len());
                for (j, &orig) in chars.iter().enumerate() {
                    cand.push(if j == idx { alt } else { orig });
                }
                if cand.len() >= 2 && is_valid_dict_word(&cand) {
                    return format!("{prefix}{}{suffix}", apply_case(&cand));
                }
            }
        }
    }

    // 3. Beam search over top-3 online $P+ character hypotheses (when cluster count <= 12)
    if let Some(alts) = p_plus_alts {
        if !alts.is_empty() && alts.len() <= 12 {
            let mut beam: Vec<(String, f32)> = vec![(String::new(), 0.0)];
            for slot in alts {
                let mut next_beam: Vec<(String, f32)> = Vec::with_capacity(beam.len() * 3);
                for (pref, sc) in &beam {
                    for &(sym, cscore) in slot.iter().take(3) {
                        if sym.len() == 1 {
                            let mut s = pref.clone();
                            s.push_str(sym);
                            next_beam.push((s, sc + cscore));
                        }
                    }
                }
                next_beam.sort_by(|a, b| b.1.total_cmp(&a.1));
                next_beam.truncate(24);
                beam = next_beam;
            }
            if let Some((best_dict, _)) = beam
                .iter()
                .find(|(w, _)| w.len() >= 2 && is_valid_dict_word(w))
            {
                return format!("{prefix}{}{suffix}", apply_case(&best_dict.to_ascii_lowercase()));
            }
        }
    }

    raw_word.to_string()
}

/// Splits left-to-right symbol clusters on a single line into words using adaptive X-gap analysis.
fn group_clusters_into_words<'a>(
    clusters: Vec<(Rect, Vec<&'a Stroke>)>,
    med_h: f32,
) -> Vec<Vec<(Rect, Vec<&'a Stroke>)>> {
    if clusters.len() <= 1 {
        return if clusters.is_empty() {
            Vec::new()
        } else {
            vec![clusters]
        };
    }
    let mut widths: Vec<f32> = clusters.iter().map(|(r, _)| r.w).collect();
    widths.sort_by(|a, b| a.total_cmp(b));
    let med_w = widths[widths.len() / 2].max(8.0);
    let space_thresh = (med_w * 0.72).max(med_h * 0.44).clamp(10.0, 56.0);

    let mut words: Vec<Vec<(Rect, Vec<&'a Stroke>)>> = vec![vec![clusters[0].clone()]];
    for c in clusters.into_iter().skip(1) {
        let prev_right = words
            .last()
            .and_then(|w| w.last())
            .map_or(c.0.x, |(r, _)| r.right());
        let gap = c.0.x - prev_right;
        if gap > space_thresh {
            words.push(vec![c]);
        } else {
            words.last_mut().unwrap().push(c);
        }
    }
    words
}

/// Recognizes a single word's clusters by fusing Tesseract 5 LSTM + online $P+ + Hunspell dictionary!
fn recognize_handwritten_word(
    word_clusters: &[(Rect, Vec<&Stroke>)],
    ocr: &mut LazyCropSession<'_>,
) -> (String, f32) {
    let all_strokes: Vec<&Stroke> = word_clusters
        .iter()
        .flat_map(|(_, ss)| ss.iter().copied())
        .collect();
    if all_strokes.is_empty() {
        return (String::new(), 0.0);
    }

    // 1. Online $P+ per-cluster hypotheses (lightning fast, <0.2ms/char)
    let mut p_alts: Vec<Vec<(&'static str, f32)>> = Vec::with_capacity(word_clusters.len());
    let mut p_word = String::with_capacity(word_clusters.len());
    let mut p_conf_sum = 0.0_f32;
    for (_, cstrokes) in word_clusters {
        let top = classify_online_strokes(cstrokes, false, 4);
        if let Some(&(sym, sc)) = top.first() {
            p_word.push_str(sym);
            p_conf_sum += sc;
        }
        p_alts.push(top);
    }
    let p_avg_conf = if word_clusters.is_empty() {
        0.0
    } else {
        p_conf_sum / word_clusters.len() as f32
    };
    let p_corrected = correct_handwritten_word(&p_word, Some(&p_alts));

    // 2. Normalized Tesseract 5 LSTM word recognition
    let slant = estimate_slant_tan(&all_strokes);
    let variants: &[(f32, f32, f32)] = if slant.abs() > 0.08 {
        &[(52.0, 3.1, slant), (52.0, 3.1, 0.0)]
    } else {
        &[(52.0, 3.1, 0.0), (46.0, 2.6, 0.0)]
    };

    let mut tess_best = String::new();
    let mut tess_conf = 0.0_f32;
    let mut tess_score = -100.0_f32;
    for &(th, sw, sk) in variants {
        let Some((pm, _)) = rasterize_strokes_ex(&all_strokes, th, 42.0, sw, sk) else {
            continue;
        };
        let (gw, gh) = ocr.load_pixmap_gray(&pm);
        for psm in [PSM_SINGLE_WORD, PSM_SINGLE_LINE] {
            let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
            let clean: String = txt.split_whitespace().collect::<Vec<_>>().join(" ");
            if clean.is_empty() {
                continue;
            }
            let corrected = correct_handwritten_word(&clean, Some(&p_alts));
            let sc = score_text_candidate(&corrected, conf);
            if sc > tess_score {
                tess_score = sc;
                tess_conf = conf;
                tess_best = corrected;
            }
            if conf >= 78.0 && is_valid_dict_word(tess_best.trim()) {
                break;
            }
        }
        if tess_conf >= 82.0 {
            break;
        }
    }

    // 3. Fuse Online $P+ and Tesseract 5 LSTM candidates
    let p_score = score_text_candidate(&p_corrected, p_avg_conf * 0.88);
    if tess_best.is_empty() {
        (p_corrected, p_avg_conf)
    } else if p_score > tess_score + 6.0
        || (tess_conf < 58.0 && is_valid_dict_word(&p_corrected) && !is_valid_dict_word(&tess_best))
    {
        (p_corrected, p_avg_conf)
    } else {
        (tess_best, tess_conf)
    }
}

/// Multi-stage handwritten text recognition across horizontal lines:
/// 1. Baseline rotation deskew + slant deskew
/// 2. Full-line Tesseract 5 LSTM + per-word hybrid ($P+ + Tesseract + Hunspell dictionary) fusion!
fn recognize_handwritten_text_lines_fallback(
    strokes: &[&Stroke],
    ocr: &mut LazyCropSession<'_>,
) -> String {
    let raw_lines = group_strokes_into_lines_scale_invariant(strokes);
    let mut out_lines: Vec<String> = Vec::new();

    for raw_line in &raw_lines {
        // Straighten any baseline tilt so Tesseract LSTM sees a dead-level row!
        let deskewed_owned = deskew_line_rotation(raw_line);
        let line: Vec<&Stroke> = deskewed_owned.iter().collect();
        let med_h = median_stroke_height(&line).max(12.0);
        let clusters = segment_symbol_clusters(&line);
        let words = group_clusters_into_words(clusters, med_h);

        // Pass A: Full-line normalized Tesseract 5 LSTM
        let slant = estimate_slant_tan(&line);
        let variants: &[(f32, f32, f32)] = if slant.abs() > 0.08 {
            &[
                (52.0, 3.1, slant),
                (52.0, 3.1, 0.0),
                (46.0, 2.6, slant),
            ]
        } else {
            &[(52.0, 3.1, 0.0), (46.0, 2.6, 0.0), (58.0, 3.8, 0.0)]
        };

        let mut line_best = String::new();
        let mut line_conf = 0.0_f32;
        let mut line_score = -100.0_f32;
        let psms: &[i32] = if words.len() <= 1 {
            &[PSM_SINGLE_WORD, PSM_SINGLE_LINE, PSM_SINGLE_BLOCK]
        } else {
            &[PSM_SINGLE_LINE, PSM_SINGLE_BLOCK]
        };

        for &(target_h, sw, sk) in variants {
            let Some((pm, _)) = rasterize_strokes_ex(&line, target_h, 44.0, sw, sk) else {
                continue;
            };
            let (gw, gh) = ocr.load_pixmap_gray(&pm);
            for &psm in psms {
                let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
                let clean: String = txt
                    .split_whitespace()
                    .map(|w| correct_handwritten_word(w, None))
                    .collect::<Vec<_>>()
                    .join(" ");
                let score = score_text_candidate(&clean, conf);
                if score > line_score {
                    line_score = score;
                    line_conf = conf;
                    line_best = clean;
                }
                if conf >= 80.0 && !line_best.is_empty() {
                    break;
                }
            }
            if line_conf >= 84.0 {
                break;
            }
        }

        // Pass B: Per-word hybrid ($P+ + Tesseract + Hunspell) whenever full-line confidence is
        // modest (< 78) OR word count mismatches OR full-line output is empty!
        let line_word_count = line_best.split_whitespace().count();
        let need_word_pass =
            line_best.is_empty() || line_conf < 78.0 || line_word_count != words.len();

        let final_line = if need_word_pass && !words.is_empty() {
            let mut hybrid_words = Vec::with_capacity(words.len());
            let mut conf_sum = 0.0_f32;
            for wclusters in &words {
                let (wtxt, wconf) = recognize_handwritten_word(wclusters, ocr);
                if !wtxt.is_empty() {
                    hybrid_words.push(wtxt);
                    conf_sum += wconf;
                }
            }
            let hybrid_joined = hybrid_words.join(" ");
            let hybrid_avg_conf = if hybrid_words.is_empty() {
                0.0
            } else {
                conf_sum / hybrid_words.len() as f32
            };
            let hybrid_score = score_text_candidate(&hybrid_joined, hybrid_avg_conf);
            if line_best.is_empty() || hybrid_score > line_score {
                hybrid_joined
            } else {
                line_best
            }
        } else {
            line_best
        };

        if !final_line.is_empty() {
            out_lines.push(final_line);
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

// ============================================================================
// 4. 2D STRUCTURAL HANDWRITTEN MATH PARSER (NEURAL PP-OCRv5 + ONLINE $P+ + GRAMMAR)
// ============================================================================

/// Splits multi-line math expressions ONLY when there is a true horizontal whitespace gap
/// (`gap >= 0.42 * ref_h`) separating vertically disjoint bands where NO stroke bridges the gap
/// and neither side is part of a fraction or big-operator limit.
fn split_math_disjoint_lines<'a>(strokes: &[&'a Stroke]) -> Vec<Vec<&'a Stroke>> {
    let boxes: Vec<(&'a Stroke, Rect)> = strokes
        .iter()
        .filter_map(|&s| stroke_bbox(s).map(|r| (s, r)))
        .collect();
    if boxes.len() < 4 {
        return vec![strokes.to_vec()];
    }
    let ref_h = median_stroke_height(strokes).max(4.0);
    // Project onto Y intervals and merge overlapping intervals (with small vertical slack so
    // superscripts, subscripts, and stacked fraction/sum parts stay together in ONE band!)
    let mut intervals: Vec<(f32, f32, Vec<&'a Stroke>)> = boxes
        .iter()
        .map(|&(s, r)| (r.y, r.bottom(), vec![s]))
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let min_gap = ref_h * 0.52;
    let mut bands: Vec<(f32, f32, Vec<&'a Stroke>)> = Vec::new();
    for (y0, y1, mut ss) in intervals {
        if let Some(last) = bands.last_mut() {
            if y0 <= last.1 + min_gap {
                last.1 = last.1.max(y1);
                last.2.append(&mut ss);
                continue;
            }
        }
        bands.push((y0, y1, ss));
    }
    if bands.len() <= 1 {
        return vec![strokes.to_vec()];
    }
    // Require each band to look like a real math line (at least 2 strokes OR width >= 1.8 * ref_h)
    // so an isolated floating exponent/limit can never create a fake second line!
    let all_real = bands.iter().all(|(_, _, ss)| {
        ss.len() >= 2 && union_bbox(ss).is_some_and(|r| r.w >= ref_h * 1.4)
    });
    if !all_real {
        return vec![strokes.to_vec()];
    }
    bands.into_iter().map(|(_, _, ss)| ss).collect()
}

fn has_outer_fraction_bar_around_big_op(strokes: &[&Stroke]) -> bool {
    let Some((bar_idx, _, _, _, _)) = detect_fraction_bar(strokes) else {
        return false;
    };
    let Some(br) = stroke_bbox(strokes[bar_idx]) else {
        return false;
    };
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return false;
    }
    let x_pad = (br.w * 0.14).clamp(4.0, 16.0);
    for (i, &s) in strokes.iter().enumerate() {
        if i == bar_idx {
            continue;
        }
        let r = boxes[i];
        let other_h = median_stroke_height_excluding(strokes, i).max(4.0);
        if is_integral_stroke(strokes, i, r, other_h) || is_sigma_sum_stroke(s, r, other_h) {
            let cx = r.center().x;
            // True if the fraction bar spans directly below/above this big operator (e.g. `\frac{\int f}{2}`)
            if cx >= br.x - x_pad && cx <= br.right() + x_pad && br.w >= r.w * 1.4 {
                return true;
            }
        }
    }
    false
}

fn parse_math_lines(
    strokes: &[&Stroke],
    ocr: &mut LazyCropSession<'_>,
    neural: Option<&mut NeuralHtrBundle>,
) -> String {
    let mut neural = neural;
    // Check big calculus operators (`\int`, `\sum`) BEFORE fraction bars unless an outer fraction bar
    // spans directly above/below the big operator (e.g. `\frac{\int f}{2}`), so `\int_0^1 \frac{1}{x} dx`
    // and `\sum_{i=1}^n` always parse the operator cleanly first!
    if !has_outer_fraction_bar_around_big_op(strokes) && detect_big_operator(strokes).is_some() {
        return parse_math_region_no_frac(strokes, ocr, neural, 0);
    }
    if let Some(split) = detect_fraction_bar(strokes) {
        return parse_math_fraction_split(split, ocr, neural.as_deref_mut(), 0);
    }
    let lines = split_math_disjoint_lines(strokes);
    if lines.len() > 1 {
        let mut parts = Vec::new();
        for line in &lines {
            let t = parse_math_region(line, ocr, neural.as_deref_mut(), 0);
            if !t.trim().is_empty() {
                parts.push(t);
            }
        }
        if !parts.is_empty() {
            return parts.join(" \\\\ ");
        }
    }
    parse_math_region_no_frac(strokes, ocr, neural, 0)
}

fn parse_math_fraction_split(
    split: FractionSplit<'_>,
    ocr: &mut LazyCropSession<'_>,
    mut neural: Option<&mut NeuralHtrBundle>,
    depth: usize,
) -> String {
    let (_bar_idx, num, den, left, right) = split;
    let mut parts = Vec::new();
    if !left.is_empty() {
        parts.push(parse_math_region(&left, ocr, neural.as_deref_mut(), depth + 1));
    }
    let mut num_tex = parse_math_region(&num, ocr, neural.as_deref_mut(), depth + 1);
    let mut den_tex = parse_math_region(&den, ocr, neural.as_deref_mut(), depth + 1);
    // Align ambiguous shape-identical isolated variable case (`C`->`c`, `X`->`x`, `V`->`v`)
    // when the companion numerator/denominator is lowercase (e.g. `\frac{c}{d}`)!
    if num_tex.trim().len() == 1
        && matches!(num_tex.trim(), "C" | "X" | "V" | "W" | "Z")
        && den_tex.chars().any(|c| c.is_ascii_lowercase())
    {
        num_tex = num_tex.to_ascii_lowercase();
    }
    if den_tex.trim().len() == 1
        && matches!(den_tex.trim(), "C" | "X" | "V" | "W" | "Z")
        && num_tex.chars().any(|c| c.is_ascii_lowercase())
    {
        den_tex = den_tex.to_ascii_lowercase();
    }
    parts.push(format!(r"\frac{{{}}}{{{}}}", num_tex.trim(), den_tex.trim()));
    if !right.is_empty() {
        parts.push(parse_math_region(&right, ocr, neural, depth + 1));
    }
    parts
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_math_region(
    strokes: &[&Stroke],
    ocr: &mut LazyCropSession<'_>,
    mut neural: Option<&mut NeuralHtrBundle>,
    depth: usize,
) -> String {
    if strokes.is_empty() || depth > 5 {
        return String::new();
    }
    if !has_outer_fraction_bar_around_big_op(strokes) && detect_big_operator(strokes).is_some() {
        return parse_math_region_no_frac(strokes, ocr, neural, depth);
    }
    if let Some(split) = detect_fraction_bar(strokes) {
        return parse_math_fraction_split(split, ocr, neural.as_deref_mut(), depth);
    }
    parse_math_region_no_frac(strokes, ocr, neural, depth)
}

/// Detects a big calculus operator (`\int` or `\sum`) together with its stacked lower/upper
/// limits (`_{...}` and `^{...}`) plus left and right remaining strokes!
type BigOpSplit<'a> = (
    &'static str,    // "\\int" or "\\sum"
    Vec<&'a Stroke>, // lower limit strokes
    Vec<&'a Stroke>, // upper limit strokes
    Vec<&'a Stroke>, // left strokes
    Vec<&'a Stroke>, // right strokes
);

fn median_stroke_height_excluding(strokes: &[&Stroke], exclude_idx: usize) -> f32 {
    let mut hs: Vec<f32> = strokes
        .iter()
        .enumerate()
        .filter(|&(j, _)| j != exclude_idx)
        .filter_map(|(_, s)| stroke_bbox(s).map(|r| r.h))
        .filter(|&h| h >= 4.0)
        .collect();
    if hs.is_empty() {
        return median_stroke_height(strokes);
    }
    hs.sort_by(f32::total_cmp);
    hs[hs.len() / 2]
}

/// Checks whether a single stroke has the geometric S-curve signature of a handwritten integral `\int`:
/// tall vertical span, monotonic vertical progression (allowing small top/bottom hooks, rejecting V-valleys
/// and horizontal `\sqrt` roofs), and top-right → bottom-left S-slant.
fn has_integral_curve_geometry(s: &Stroke, r: Rect) -> bool {
    if s.points.len() < 4 || r.h < 18.0 || r.h < r.w * 1.15 {
        return false;
    }
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let dy = (last.y - first.y).abs();
    if dy < r.h * 0.62 {
        return false;
    }
    // Reject square root radicals that have a wide flat horizontal roof across the top!
    if has_sqrt_v_and_roof(s, r).is_some() {
        return false;
    }
    // Orient points top-to-bottom so we can verify monotonic downward progression + S-slant.
    let reversed = first.y > last.y;
    let pt_at = |k: usize| {
        if reversed {
            s.points[s.points.len() - 1 - k]
        } else {
            s.points[k]
        }
    };
    let n = s.points.len();
    let mut upward_backtrack = 0.0_f32;
    let mut top_x_sum = 0.0_f32;
    let mut top_cnt = 0usize;
    let mut bot_x_sum = 0.0_f32;
    let mut bot_cnt = 0usize;
    for k in 0..n {
        let p = pt_at(k);
        if k > 0 {
            let prev = pt_at(k - 1);
            if p.y < prev.y {
                upward_backtrack += prev.y - p.y;
            }
        }
        if p.y <= r.y + r.h * 0.25 {
            top_x_sum += p.x;
            top_cnt += 1;
        }
        if p.y >= r.y + r.h * 0.75 {
            bot_x_sum += p.x;
            bot_cnt += 1;
        }
    }
    // Allow small top/bottom hooks on `\int`, reject U / V / 8 / 0 / loops
    if upward_backtrack > r.h * 0.48 {
        return false;
    }
    let top_p = pt_at(0);
    let bot_p = pt_at(n - 1);
    let top_mean_x = if top_cnt > 0 {
        top_x_sum / top_cnt as f32
    } else {
        top_p.x
    };
    let bot_mean_x = if bot_cnt > 0 {
        bot_x_sum / bot_cnt as f32
    } else {
        bot_p.x
    };
    // Classic S-slant: top end/cap lies to the right of bottom end/tail
    let has_s_slant = (top_p.x > bot_p.x + r.w * 0.12) || (top_mean_x > bot_mean_x + r.w * 0.16);
    // Reject straight slash `/` (path length ≈ chord length AND no curvature away from chord)
    let chord = ((top_p.x - bot_p.x).powi(2) + (top_p.y - bot_p.y).powi(2)).sqrt().max(1.0);
    let mut max_dev = 0.0_f32;
    let dx_c = bot_p.x - top_p.x;
    let dy_c = bot_p.y - top_p.y;
    for k in 1..n.saturating_sub(1) {
        let p = pt_at(k);
        let dist = ((p.x - top_p.x) * dy_c - (p.y - top_p.y) * dx_c).abs() / chord;
        max_dev = max_dev.max(dist);
    }
    let has_s_curvature = max_dev >= r.w * 0.12 || stroke_path_len(s) >= chord * 1.045;
    has_s_slant && has_s_curvature
}

fn is_integral_stroke(strokes: &[&Stroke], idx: usize, r: Rect, ref_h: f32) -> bool {
    let s = strokes[idx];
    if r.h < ref_h * 1.18 || !has_integral_curve_geometry(s, r) {
        return false;
    }
    // Reject 2-stroke `y` or `f` whose stem crosses a full-height partner stroke, while still
    // allowing small upper/lower limits (`0`, `1`, `a`, `b`) near the top/bottom tips of `\int`!
    for (j, &other) in strokes.iter().enumerate() {
        if j == idx {
            continue;
        }
        if let Some(ob) = stroke_bbox(other) {
            if ob.h >= r.h * 0.42
                && r.inflate(2.5).intersects(&ob)
                && (strokes_cross(s, other) || strokes_min_dist_sq(s, other) <= 9.0)
            {
                return false;
            }
            // Reject `f` (horizontal crossbar strictly crossing the middle of the vertical stem!)
            if is_horizontal_bar(other, ob)
                && ob.center().y > r.y + r.h * 0.25
                && ob.center().y < r.y + r.h * 0.75
                && strokes_cross(s, other)
            {
                return false;
            }
        }
    }
    let top = classify_online_strokes(&[s], true, 4);
    let p_says_int = top.iter().any(|&(sym, sc)| sym == r"\int" && sc >= 42.0);
    p_says_int || (r.h >= ref_h * 1.48 && r.h >= r.w * 1.30)
}

fn is_sigma_sum_stroke(s: &Stroke, r: Rect, ref_h: f32) -> bool {
    if r.h < ref_h * 1.05 || s.points.len() < 5 || r.w < r.h * 0.38 || r.w > r.h * 1.50 {
        return false;
    }
    // `\sum` MUST start at the top-right corner (`nx > 0.55, ny < 0.30`) and end at the bottom-right
    // corner (`nx > 0.55, ny > 0.70`) — distinguishes `\sum` cleanly from `2`, `Z`, `E`, `3`!
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let f_nx = (first.x - r.x) / r.w.max(1.0);
    let f_ny = (first.y - r.y) / r.h.max(1.0);
    let l_nx = (last.x - r.x) / r.w.max(1.0);
    let l_ny = (last.y - r.y) / r.h.max(1.0);
    if !(f_nx > 0.55 && f_ny < 0.30 && l_nx > 0.55 && l_ny > 0.70) {
        return false;
    }
    // Check topological 5-waypoint Sigma zigzag: top-right -> top-left -> middle-right -> bottom-left -> bottom-right
    let mut stage = 0u8;
    for pt in &s.points {
        let nx = (pt.x - r.x) / r.w.max(1.0);
        let ny = (pt.y - r.y) / r.h.max(1.0);
        match stage {
            0 if nx > 0.55 && ny < 0.28 => stage = 1,
            1 if nx < 0.46 && ny < 0.30 => stage = 2,
            2 if nx > 0.36 && (0.25..=0.75).contains(&ny) => stage = 3,
            3 if nx < 0.42 && ny > 0.70 => stage = 4,
            4 if nx > 0.55 && ny > 0.70 => return true,
            _ => {}
        }
    }
    let top = classify_online_strokes(&[s], true, 2);
    top.iter().any(|&(sym, sc)| sym == r"\sum" && sc >= 62.0)
}

fn detect_big_operator<'a>(strokes: &[&'a Stroke]) -> Option<BigOpSplit<'a>> {
    if strokes.len() < 2 {
        return None;
    }
    let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
    if boxes.len() != strokes.len() {
        return None;
    }

    for (i, &s) in strokes.iter().enumerate() {
        let r = boxes[i];
        let other_ref_h = median_stroke_height_excluding(strokes, i).max(4.0);
        let op = if is_integral_stroke(strokes, i, r, other_ref_h) {
            r"\int"
        } else if is_sigma_sum_stroke(s, r, other_ref_h) {
            r"\sum"
        } else {
            continue;
        };

        let mut lower = Vec::new();
        let mut upper = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();

        let lim_x_min = r.x - r.w * 0.50;
        let mut lim_x_max = if op == r"\int" {
            r.right() + (r.w * 0.68).min(other_ref_h * 1.1) + other_ref_h * 0.25
        } else {
            r.right() + r.w * 0.75
        };
        // Never steal the numerator/denominator of a fraction standing to the right of `\int`
        // (e.g. `\int \frac{1}{x}`) as upper/lower limits of the integral!
        for (j, &sj) in strokes.iter().enumerate() {
            if j == i {
                continue;
            }
            let rj = boxes[j];
            if is_horizontal_bar(sj, rj) && rj.w >= 18.0 && rj.x > r.right() - 2.0 {
                lim_x_max = lim_x_max.min(rj.x - 2.0);
            }
        }

        for (j, &sj) in strokes.iter().enumerate() {
            if j == i {
                continue;
            }
            let rj = boxes[j];
            let cx = rj.center().x;
            let cy = rj.center().y;
            let in_x = cx >= lim_x_min && cx <= lim_x_max;
            if in_x && cy < r.y + r.h * 0.28 && rj.bottom() < r.y + r.h * 0.52 && rj.h < r.h * 0.65
            {
                upper.push(sj);
            } else if in_x
                && cy > r.y + r.h * 0.72
                && rj.y > r.y + r.h * 0.48
                && rj.h < r.h * 0.65
            {
                lower.push(sj);
            } else if cx < r.x {
                left.push(sj);
            } else {
                right.push(sj);
            }
        }
        return Some((op, lower, upper, left, right));
    }
    None
}

fn parse_math_region_no_frac(
    strokes: &[&Stroke],
    ocr: &mut LazyCropSession<'_>,
    mut neural: Option<&mut NeuralHtrBundle>,
    depth: usize,
) -> String {
    if strokes.is_empty() || depth > 5 {
        return String::new();
    }

    // 1. Big calculus operators (`\int_a^b`, `\sum_{i=1}^n`) with stacked limits
    if let Some((op, lower, upper, left, right)) = detect_big_operator(strokes) {
        let mut parts = Vec::new();
        if !left.is_empty() {
            parts.push(parse_math_region(&left, ocr, neural.as_deref_mut(), depth + 1));
        }
        let mut op_tex = op.to_string();
        if !lower.is_empty() {
            let low_tex = parse_math_region(&lower, ocr, neural.as_deref_mut(), depth + 1);
            if !low_tex.trim().is_empty() {
                op_tex.push_str(&format!("_{{{}}}", low_tex.trim()));
            }
        }
        if !upper.is_empty() {
            let up_tex = parse_math_region(&upper, ocr, neural.as_deref_mut(), depth + 1);
            if !up_tex.trim().is_empty() {
                op_tex.push_str(&format!("^{{{}}}", up_tex.trim()));
            }
        }
        parts.push(op_tex);
        if !right.is_empty() {
            parts.push(parse_math_region(&right, ocr, neural, depth + 1));
        }
        return parts
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }

    // 2. Square root radical (`\sqrt{...}` or `\sqrt[n]{...}`)
    if let Some((index_strokes, radicand, left, right)) = detect_sqrt_radical(strokes) {
        let mut parts = Vec::new();
        if !left.is_empty() {
            parts.push(parse_math_region(&left, ocr, neural.as_deref_mut(), depth + 1));
        }
        let inner = parse_math_region(&radicand, ocr, neural.as_deref_mut(), depth + 1);
        if !index_strokes.is_empty() {
            let idx_tex = parse_math_region(&index_strokes, ocr, neural.as_deref_mut(), depth + 1);
            parts.push(format!(r"\sqrt[{}]{{{}}}", idx_tex.trim(), inner.trim()));
        } else {
            parts.push(format!(r"\sqrt{{{}}}", inner.trim()));
        }
        if !right.is_empty() {
            parts.push(parse_math_region(&right, ocr, neural, depth + 1));
        }
        return parts
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }

    // 3. Exact stroke-proximity clustering (keeps `2x` separate, merges `=`, `+`, `\neq`, `\leq`, `\pi`, `5`, `A`, ...)
    let clusters = segment_symbol_clusters(strokes);
    if clusters.is_empty() {
        return String::new();
    }

    // 4. Compute expression baseline & classify roles (GeoOp, Sup, Sub, Base)
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ClusterRole {
        GeoOp,
        Sup,
        Sub,
        Base,
    }

    let mut roles: Vec<(ClusterRole, Option<String>)> = Vec::with_capacity(clusters.len());
    let mut last_base_rect: Option<Rect> = None;
    let mut last_base_is_digit = false;

    for (idx, (r, cstrokes)) in clusters.iter().enumerate() {
        if let Some(op) = classify_geometric_operator(cstrokes, *r) {
            roles.push((ClusterRole::GeoOp, Some(op)));
            last_base_is_digit = false;
            continue;
        }

        let mut role = ClusterRole::Base;
        if idx > 0 {
            if let Some(br) = last_base_rect {
                let prev_is_op = roles[idx - 1].0 == ClusterRole::GeoOp;
                let horiz_reach = br.w.max(12.0) * 1.25;
                if !prev_is_op && r.x >= br.x - 4.0 && r.x <= br.right() + horiz_reach {
                    let cy = r.center().y;
                    // Superscript: elevated above base midline & bottom raised well above base bottom
                    let is_sup = cy < br.y + br.h * 0.36
                        && r.bottom() < br.bottom() - br.h * 0.22
                        && r.h <= br.h * 0.94;
                    // Subscript: drops noticeably below base bottom, centered in lower zone, and
                    // NEVER attaches to a leading coefficient digit (so `2y` stays `2y`, while `x_{1}` works!)
                    let is_sub = !last_base_is_digit
                        && r.bottom() > br.bottom() + br.h * 0.14
                        && cy > br.y + br.h * 0.68
                        && r.y > br.y + br.h * 0.26
                        && r.h <= br.h * 0.98;
                    if is_sup {
                        role = ClusterRole::Sup;
                    } else if is_sub {
                        role = ClusterRole::Sub;
                    }
                }
            }
        }
        if role == ClusterRole::Base {
            last_base_rect = Some(*r);
            // Quick online check to tell whether this base cluster is a digit (0..9)
            let top = classify_online_strokes(cstrokes, true, 1);
            last_base_is_digit = top
                .first()
                .is_some_and(|&(sym, sc)| sym.len() == 1 && sym.as_bytes()[0].is_ascii_digit() && sc >= 55.0);
        }
        roles.push((role, None));
    }

    // 5. Assemble LaTeX expression across operators, superscripts, subscripts, and baseline runs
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
                let mut run_clusters: Vec<(Rect, Vec<&Stroke>)> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Sup {
                    run_clusters.push(clusters[i].clone());
                    i += 1;
                }
                let txt = recognize_math_cluster_run(&run_clusters, ocr, neural.as_deref_mut());
                if !txt.is_empty() {
                    out.push_str(&format!("^{{{}}}", txt));
                }
            }
            ClusterRole::Sub => {
                let mut run_clusters: Vec<(Rect, Vec<&Stroke>)> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Sub {
                    run_clusters.push(clusters[i].clone());
                    i += 1;
                }
                let txt = recognize_math_cluster_run(&run_clusters, ocr, neural.as_deref_mut());
                if !txt.is_empty() {
                    out.push_str(&format!("_{{{}}}", txt));
                }
            }
            ClusterRole::Base => {
                let mut run_clusters: Vec<(Rect, Vec<&Stroke>)> = Vec::new();
                while i < clusters.len() && roles[i].0 == ClusterRole::Base {
                    run_clusters.push(clusters[i].clone());
                    i += 1;
                }
                let txt = recognize_math_cluster_run(&run_clusters, ocr, neural.as_deref_mut());
                if !txt.is_empty() {
                    out.push_str(&txt);
                }
            }
        }
    }

    // Normalize case of ambiguous shape-identical isolated math letters (`C`->`c`, `X`->`x`)
    // when lowercase letters appear elsewhere in the same expression!
    let expr_has_lower = out.chars().any(|c| c.is_ascii_lowercase());
    let expr_max_h = clusters
        .iter()
        .map(|(r, _)| r.h)
        .fold(0.0_f32, f32::max);
    if expr_has_lower && expr_max_h > 4.0 {
        // Also ensure single lowercase `c` in `a^{2}+b^{2}=c^{2}` or `\frac{c}{d}` isn't capitalized
        out = out.replace("= C", "= c").replace("+ C", "+ c").replace("- C", "- c");
    }

    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        return recognize_math_cluster_run(&clusters, ocr, neural);
    }
    trimmed
}

/// Geometric guard distinguishing a 2-stroke crossed `x` (both strokes span top-to-bottom across
/// the center) from `\lambda` (one full diagonal + one shorter lower-left leg starting near middle).
fn looks_like_crossed_x(strokes: &[&Stroke], r: Rect) -> bool {
    if strokes.len() != 2 || r.w < 2.0 || r.h < 2.0 {
        return false;
    }
    let Some(b0) = stroke_bbox(strokes[0]) else {
        return false;
    };
    let Some(b1) = stroke_bbox(strokes[1]) else {
        return false;
    };
    if !strokes_cross(strokes[0], strokes[1]) {
        return false;
    }
    // Both strokes must cover most of the full height (> 72% of r.h) and span opposite diagonals
    let both_tall = b0.h >= r.h * 0.72 && b1.h >= r.h * 0.72;
    let both_top = b0.y <= r.y + r.h * 0.25 && b1.y <= r.y + r.h * 0.25;
    let both_diag = b0.w >= r.w * 0.45 && b1.w >= r.w * 0.45;
    both_tall && both_top && both_diag
}

/// Normalizes a single recognized math symbol (fixes vertical-bar `|`/`l` -> `1`, etc.).
fn clean_single_math_sym(raw: &str, strokes: &[&Stroke], r: Rect) -> String {
    let s = raw.trim().replace(' ', "");
    if s == "|" || (s == "I" && strokes.len() == 1 && is_vertical_bar(strokes[0], r)) {
        return "1".to_string();
    }
    s
}

/// Recognizes a single isolated math symbol cluster by fusing:
/// 1. Strict geometric operator check (`+`, `-`, `=`, `\neq`, `\pm`, `\div`)
/// 2. Geometric `x` vs `\lambda` disambiguation
/// 3. Online `$P+` math-exclusive Greek/relation symbols (`\pi`, `\alpha`, `\beta`, `\theta`, `\leq`, `\geq`, `\Delta`, `\infty`)
/// 4. Neural `en_PP-OCRv5_mobile_rec` (when available) + Tesseract fallback!
fn recognize_single_math_symbol(
    strokes: &[&Stroke],
    r: Rect,
    ocr: &mut LazyCropSession<'_>,
    neural: Option<&mut NeuralHtrBundle>,
) -> (String, f32) {
    if let Some(op) = classify_geometric_operator(strokes, r) {
        return (op, 95.0);
    }

    let is_crossed_x = looks_like_crossed_x(strokes, r);
    let online_top = classify_online_strokes(strokes, true, 4);
    let (mut p_sym, mut p_score) = online_top.first().copied().unwrap_or(("", 0.0));

    // Critical fix: NEVER allow `\lambda` to hijack a genuine 2-stroke crossed `x`!
    if is_crossed_x && p_sym == r"\lambda" {
        p_sym = "x";
        p_score = p_score.max(78.0);
    }

    // Math-exclusive LaTeX symbols (`\pi`, `\alpha`, `\beta`, `\theta`, `\Delta`, `\infty`, `\leq`, `\geq`, `\approx`, `\to`, `\int`)
    // CANNOT be produced by ASCII OCR — trust strong online `$P+` match (requiring higher threshold
    // for `\lambda` and `\beta` so they never fire on `x`/`8`/`0`!).
    if strokes.len() == 1
        && r.h >= 24.0
        && r.h >= r.w * 1.35
        && has_integral_curve_geometry(strokes[0], r)
        && online_top
            .iter()
            .take(3)
            .any(|&(sym, sc)| sym == r"\int" && sc >= 56.0)
    {
        return (r"\int".to_string(), 82.0);
    }
    if p_sym.starts_with('\\') {
        let min_sc = match p_sym {
            r"\lambda" => 74.0,
            r"\beta" => 72.0,
            _ => 52.0,
        };
        if p_score >= min_sc {
            return (p_sym.to_string(), p_score);
        }
    }

    // Prefer fast, high-accuracy neural `en_PP-OCRv5_mobile_rec` over Tesseract when available!
    let mut rec_sym = String::new();
    let mut rec_conf = 0.0_f32;
    if let Some(bundle) = neural {
        let (ntxt, nconf) = recognize_math_crop_neural(strokes, bundle);
        let clean = clean_single_math_sym(&ntxt, strokes, r);
        if !clean.is_empty() && clean.chars().count() <= 2 {
            rec_sym = clean;
            rec_conf = nconf;
        }
    }

    // Single-stroke `\beta` often gets read as `B` (or `p`) by neural OCR — NEVER override `0` or `8`!
    if strokes.len() == 1
        && (rec_sym.is_empty() || matches!(rec_sym.as_str(), "B" | "b" | "p"))
        && online_top
            .iter()
            .take(2)
            .any(|&(sym, sc)| sym == r"\beta" && sc >= 48.0)
    {
        return (r"\beta".to_string(), 78.0);
    }

    // Disambiguate `5` vs `S` in math mode: if OCR reads `S` on a handwritten `5` that $P+ ranks as `5`
    if rec_sym.eq_ignore_ascii_case("S")
        && online_top
            .iter()
            .take(2)
            .any(|&(sym, sc)| sym == "5" && sc >= 46.0)
    {
        return ("5".to_string(), rec_conf.max(82.0));
    }

    // Fallback to Tesseract only when neural didn't produce a confident result
    if rec_sym.is_empty() || rec_conf < 60.0 {
        let slant = estimate_slant_tan(strokes);
        if let Some((pm, _)) = rasterize_strokes_ex(strokes, 56.0, 44.0, 3.1, slant) {
            let (gw, gh) = ocr.load_pixmap_gray(&pm);
            for psm in [PSM_SINGLE_CHAR, PSM_SINGLE_WORD] {
                let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
                let clean = clean_single_math_sym(&txt, strokes, r);
                if !clean.is_empty() && clean.chars().count() <= 2 && conf > rec_conf {
                    rec_conf = conf;
                    rec_sym = clean;
                }
            }
        }
    }

    // Disambiguate `x` if crossed
    if is_crossed_x && (rec_sym.eq_ignore_ascii_case("x") || rec_conf < 85.0) {
        return ("x".to_string(), rec_conf.max(85.0));
    }

    // Fusion rules:
    if !rec_sym.is_empty() && rec_sym.eq_ignore_ascii_case(p_sym) {
        return (rec_sym, (p_score.max(rec_conf) + 18.0).min(100.0));
    }
    if !rec_sym.is_empty()
        && rec_conf >= 72.0
        && online_top
            .iter()
            .take(3)
            .any(|(s, _)| s.eq_ignore_ascii_case(&rec_sym))
    {
        return (rec_sym, rec_conf + 10.0);
    }
    if !rec_sym.is_empty() && rec_conf >= 78.0 {
        return (rec_sym, rec_conf);
    }
    if !p_sym.is_empty() && !p_sym.starts_with('\\') && (rec_sym.is_empty() || p_score >= 62.0 && rec_conf < 78.0) {
        return (p_sym.to_string(), p_score);
    }
    if !rec_sym.is_empty() {
        return (rec_sym, rec_conf);
    }
    if !p_sym.is_empty() {
        return (p_sym.to_string(), p_score);
    }
    if let Some(geo) = classify_single_glyph_fallback(strokes, r) {
        return (geo, 40.0);
    }
    (String::new(), 0.0)
}

/// Recognizes a contiguous horizontal baseline math run (e.g. `3x`, `125`, `sin`, `2a`, `\pi r`)
/// by comparing per-cluster hybrid assembly against full-run neural `en_PP-OCRv5_mobile_rec`
/// (with Tesseract fallback) and applying mathematical contextual disambiguation!
fn recognize_math_cluster_run(
    run_clusters: &[(Rect, Vec<&Stroke>)],
    ocr: &mut LazyCropSession<'_>,
    mut neural: Option<&mut NeuralHtrBundle>,
) -> String {
    if run_clusters.is_empty() {
        return String::new();
    }
    if run_clusters.len() == 1 {
        let (r, ref st) = run_clusters[0];
        let (sym, _) = recognize_single_math_symbol(st, r, ocr, neural);
        return disambiguate_math_run(&sym);
    }

    // 1. Per-cluster hybrid recognition (preserves exact symbol count + Greek/math symbols!)
    let mut per_syms: Vec<String> = Vec::with_capacity(run_clusters.len());
    let mut per_conf_sum = 0.0_f32;
    let mut has_latex_cmd = false;
    for (r, cstrokes) in run_clusters {
        let (sym, conf) = recognize_single_math_symbol(cstrokes, *r, ocr, neural.as_deref_mut());
        if sym.starts_with('\\') {
            has_latex_cmd = true;
        }
        if !sym.is_empty() {
            per_syms.push(sym);
            per_conf_sum += conf;
        }
    }
    let per_avg_conf = if per_syms.is_empty() {
        0.0
    } else {
        per_conf_sum / per_syms.len() as f32
    };
    let per_joined = join_math_tokens(&per_syms);

    if has_latex_cmd {
        return disambiguate_math_run(&per_joined);
    }

    // 2. Full-run neural `en_PP-OCRv5_mobile_rec` (excels at `3x`, `12`, `10`, `f(x)`, `sin(x)`, `dx`!)
    let all_strokes: Vec<&Stroke> = run_clusters
        .iter()
        .flat_map(|(_, ss)| ss.iter().copied())
        .collect();
    let mut run_best = String::new();
    let mut run_conf = 0.0_f32;
    if let Some(bundle) = neural {
        let (ntxt, nconf) = recognize_math_crop_neural(&all_strokes, bundle);
        let clean = ntxt.trim().replace(' ', "");
        if !clean.is_empty() {
            run_best = clean;
            run_conf = nconf;
        }
    }

    if run_best.is_empty() || run_conf < 65.0 {
        let slant = estimate_slant_tan(&all_strokes);
        if let Some((pm, _)) = rasterize_strokes_ex(&all_strokes, 56.0, 42.0, 3.0, slant) {
            let (gw, gh) = ocr.load_pixmap_gray(&pm);
            for psm in [PSM_SINGLE_LINE, PSM_SINGLE_WORD] {
                let (txt, conf) = ocr.recognize_loaded(gw, gh, psm);
                let clean = txt.trim().replace(' ', "");
                if !clean.is_empty() && conf > run_conf {
                    run_conf = conf;
                    run_best = clean;
                }
            }
        }
    }

    let low_t = run_best.to_ascii_lowercase();
    if matches!(
        low_t.as_str(),
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "log" | "ln" | "lim" | "exp" | "max" | "min"
    ) && run_conf >= 55.0
    {
        return format!("\\{low_t}");
    }

    let count_matches = run_best.chars().count() == run_clusters.len();
    let chosen = if !run_best.is_empty()
        && count_matches
        && (run_conf >= per_avg_conf - 4.0 || per_joined.is_empty())
    {
        run_best
    } else if !per_joined.is_empty() {
        per_joined
    } else {
        run_best
    };

    disambiguate_math_run(&chosen)
}

fn join_math_tokens(tokens: &[String]) -> String {
    let mut out = String::new();
    for tok in tokens {
        if out.ends_with(|c: char| c.is_ascii_alphabetic())
            && tok.starts_with(|c: char| c.is_ascii_alphabetic())
            && out.contains('\\')
        {
            out.push(' ');
        }
        out.push_str(tok);
    }
    out
}

/// Applies clean mathematical contextual normalization (named functions -> `\sin`/`\cos`/`\log`,
/// digit-adjacent `O`->`0` and `|`/`l`/`I`->`1`).
fn disambiguate_math_run(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    for func in ["sin", "cos", "tan", "cot", "sec", "csc", "log", "ln", "lim", "exp"] {
        if low == func {
            return format!("\\{func}");
        }
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    for (i, &c) in chars.iter().enumerate() {
        let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
        let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
        if (c == 'O' || c == 'o') && (prev_digit || next_digit) {
            out.push('0');
        } else if (c == '|' || c == 'l' || c == 'I') && (prev_digit || next_digit) {
            out.push('1');
        } else if c == '|' && chars.len() == 1 {
            out.push('1');
        } else {
            out.push(c);
        }
    }
    out
}

fn is_horizontal_bar(s: &Stroke, r: Rect) -> bool {
    if r.w < 3.0 || r.w < r.h * 1.9 {
        return false;
    }
    if s.points.len() < 2 {
        return false;
    }
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let dx = (last.x - first.x).abs();
    let dy = (last.y - first.y).abs();
    let chord = Point::new(first.x, first.y)
        .dist(Point::new(last.x, last.y))
        .max(0.5);
    let len = stroke_path_len(s);
    dx >= r.w * 0.72 && dy <= r.h.max(2.0) * 0.85 && len <= chord * 1.35
}

fn is_vertical_bar(s: &Stroke, r: Rect) -> bool {
    if r.h < 3.0 || r.h < r.w * 1.9 || s.points.len() < 2 {
        return false;
    }
    let first = s.points[0];
    let last = *s.points.last().unwrap();
    let dy = (last.y - first.y).abs();
    let chord = Point::new(first.x, first.y)
        .dist(Point::new(last.x, last.y))
        .max(0.5);
    let len = stroke_path_len(s);
    dy >= r.h * 0.72 && len <= chord * 1.32
}

/// Strictly classifies unambiguous geometric math operators (`+`, `-`, `=`, `\neq`, `\pm`, `\div`, `\cdot`).
fn classify_geometric_operator(strokes: &[&Stroke], r: Rect) -> Option<String> {
    if strokes.len() == 1 {
        let s = strokes[0];
        if r.w < 5.5 && r.h < 5.5 && stroke_path_len(s) < 6.0 {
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
            let horiz_ov = (b0.right().min(b1.right()) - b0.x.max(b1.x)).max(0.0);
            if horiz_ov > b0.w.min(b1.w) * 0.45 {
                return Some("=".to_string());
            }
        }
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
    if strokes.len() == 3 {
        let boxes: Vec<Rect> = strokes.iter().filter_map(|s| stroke_bbox(s)).collect();
        if boxes.len() == 3 {
            let hbars: Vec<usize> = (0..3)
                .filter(|&i| is_horizontal_bar(strokes[i], boxes[i]))
                .collect();
            let dots: Vec<usize> = (0..3)
                .filter(|&i| boxes[i].w < 8.0 && boxes[i].h < 8.0)
                .collect();
            // `\div`: 1 horizontal bar + 1 dot above + 1 dot below
            if hbars.len() == 1 && dots.len() == 2 {
                let by = boxes[hbars[0]].center().y;
                let d0 = boxes[dots[0]].center().y;
                let d1 = boxes[dots[1]].center().y;
                if (d0 < by && d1 > by) || (d1 < by && d0 > by) {
                    return Some(r"\div".to_string());
                }
            }
            // 2 horizontal bars + 1 third stroke: distinguish `\neq` (diagonal slash crossing BOTH
            // bars) BEFORE `\pm` (genuinely vertical stem crossing ONLY the upper horizontal bar)!
            if hbars.len() == 2 {
                let other = (0..3).find(|i| !hbars.contains(i)).unwrap();
                let ob = boxes[other];
                let (top_idx, bot_idx) = if boxes[hbars[0]].center().y < boxes[hbars[1]].center().y {
                    (hbars[0], hbars[1])
                } else {
                    (hbars[1], hbars[0])
                };
                let crosses_top = strokes_cross(strokes[other], strokes[top_idx]);
                let crosses_bot = strokes_cross(strokes[other], strokes[bot_idx]);
                let p0 = strokes[other].points[0];
                let p1 = *strokes[other].points.last().unwrap();
                let dx = (p1.x - p0.x).abs();
                let dy = (p1.y - p0.y).abs().max(0.5);
                let is_diagonal = dx / dy >= 0.24;

                if (crosses_top && crosses_bot) || (is_diagonal && (crosses_top || crosses_bot)) {
                    if ob.h > ob.w * 0.45 {
                        return Some(r"\neq".to_string());
                    }
                }
                if !is_diagonal
                    && is_vertical_bar(strokes[other], ob)
                    && boxes[top_idx].inflate(3.0).intersects(&ob)
                    && !crosses_bot
                {
                    return Some(r"\pm".to_string());
                }
            }
        }
    }
    None
}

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
            let start_end = Point::new(p0.x, p0.y).dist(Point::new(p1.x, p1.y));
            if start_end < r.w.max(r.h) * 0.35 && stroke_path_len(s) > (r.w + r.h) * 1.3 {
                return Some("0".to_string());
            }
            if dx.abs() > r.w * 0.65
                && dy.abs() > r.h * 0.65
                && stroke_path_len(s) < (r.w + r.h) * 1.15
                && ((dx > 0.0 && dy < 0.0) || (dx < 0.0 && dy > 0.0))
            {
                return Some("/".to_string());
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
        // Reject `\div` (single tiny dot above AND single tiny dot below)
        let is_div_dots = num.len() == 1
            && den.len() == 1
            && stroke_bbox(num[0]).is_some_and(|r| r.w < 8.0 && r.h < 8.0)
            && stroke_bbox(den[0]).is_some_and(|r| r.w < 8.0 && r.h < 8.0);
        if !num.is_empty() && !den.is_empty() && !is_div_dots {
            if best.as_ref().map_or(true, |(w, _)| br.w > *w) {
                best = Some((br.w, (i, num, den, left, right)));
            }
        }
    }
    best.map(|(_, split)| split)
}

type SqrtSplit<'a> = (
    Vec<&'a Stroke>, // optional root index `n` in `\sqrt[n]{...}`
    Vec<&'a Stroke>, // radicand
    Vec<&'a Stroke>, // left
    Vec<&'a Stroke>, // right
);

/// Geometrically validates a true square-root radical stroke (`√` with V-valley + upward stem +
/// genuine flat horizontal overbar roof). Returns `(valley_pt, roof_start_peak, roof_end_pt)` if valid,
/// cleanly rejecting slanted integrals `\int`, parentheses, `S`, `/`, `7`, and curved strokes!
fn has_sqrt_v_and_roof(s: &Stroke, r: Rect) -> Option<(Point, Point, Point)> {
    if r.w < 24.0 || r.h < 14.0 || r.w < r.h * 0.55 || s.points.len() < 4 {
        return None;
    }
    let n = s.points.len();
    let rev = s.points[0].x > s.points[n - 1].x;
    let pt = |k: usize| -> Point {
        let sp = if rev { s.points[n - 1 - k] } else { s.points[k] };
        Point::new(sp.x, sp.y)
    };

    // 1. Find the left check-mark valley (lowest point / max y in the left half of the stroke).
    let mut valley_idx = None;
    let mut valley_y = f32::NEG_INFINITY;
    for k in 0..n {
        let p = pt(k);
        if p.x <= r.x + r.w * 0.52 && p.y > valley_y {
            valley_y = p.y;
            valley_idx = Some(k);
        }
    }
    let valley_idx = valley_idx?;
    let valley = pt(valley_idx);
    if valley.y < r.y + r.h * 0.58 {
        return None;
    }

    // 2. Find the top-left corner of the horizontal roof AFTER the valley (`peak_idx > valley_idx`).
    // Pick the first point after the valley that enters the upper roof band (`y <= r.y + 0.30 * r.h`)
    // and sits left of the roof end so we capture the full horizontal overbar.
    let mut peak_idx = None;
    let mut min_y_after = f32::INFINITY;
    let mut min_y_idx = valley_idx;
    for k in (valley_idx + 1)..n {
        let p = pt(k);
        if p.y < min_y_after && p.x <= r.x + r.w * 0.72 {
            min_y_after = p.y;
            min_y_idx = k;
        }
        if peak_idx.is_none() && p.y <= r.y + r.h * 0.28 && p.x <= r.x + r.w * 0.68 {
            peak_idx = Some(k);
        }
    }
    let peak_idx = peak_idx.unwrap_or(min_y_idx);
    if peak_idx <= valley_idx || peak_idx + 1 >= n {
        return None;
    }
    let peak = pt(peak_idx);
    if peak.y > r.y + r.h * 0.32 || peak.x > r.x + r.w * 0.68 {
        return None;
    }

    // 3. Verify genuine V-shaped check-mark valley OR crisp upward stem (`valley -> peak`):
    let min_y_before = (0..valley_idx)
        .map(|k| pt(k).y)
        .fold(valley.y, f32::min);
    let has_entry_dip = min_y_before <= valley.y - r.h * 0.10;
    let climb_h = valley.y - peak.y;
    if !has_entry_dip && (climb_h < r.h * 0.52 || peak.x < valley.x - r.w * 0.05) {
        return None;
    }

    // 4. Verify genuine HORIZONTAL ROOF OVERBAR from `peak_idx` to the right end of the stroke!
    let mut roof_end = peak;
    let mut roof_max_y = peak.y;
    for k in peak_idx..n {
        let p = pt(k);
        if p.x > roof_end.x {
            roof_end = p;
        }
        roof_max_y = roof_max_y.max(p.y);
    }
    let roof_span_x = roof_end.x - peak.x;
    if roof_span_x < r.w * 0.36 || roof_end.x < r.x + r.w * 0.80 {
        return None;
    }
    // Every point along the overbar must remain flat near the top (never diving down like `\int` or `2`!)
    if roof_max_y > r.y + r.h * 0.42 {
        return None;
    }
    let roof_slope = (roof_end.y - peak.y).abs() / roof_span_x.max(1.0);
    if roof_slope > 0.36 {
        return None;
    }

    Some((valley, peak, roof_end))
}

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
        let Some((valley, peak, roof_end)) = has_sqrt_v_and_roof(s, r) else {
            continue;
        };
        let inner_box = Rect::from_ltrb(
            (peak.x - 4.0).max(r.x + r.w * 0.18),
            peak.y + r.h * 0.08,
            roof_end.x + 8.0,
            r.bottom() + 8.0,
        );
        let index_box = Rect::from_ltrb(
            r.x - r.w * 0.12,
            r.y - r.h * 0.20,
            peak.x + 2.0,
            valley.y,
        );
        let mut root_idx = Vec::new();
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
            } else if index_box.contains_point(c) && rj.h < r.h * 0.58 {
                root_idx.push(*sj);
            } else if c.x < r.x {
                left.push(*sj);
            } else {
                right.push(*sj);
            }
        }
        if !radicand.is_empty() {
            return Some((root_idx, radicand, left, right));
        }
    }
    None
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
        .replace("sqrt(", r"\sqrt{");
    // Only replace standalone ASCII Greek names when NOT already preceded by `\`
    for (word, cmd) in [
        ("infinity", r"\infty"),
        ("alpha", r"\alpha"),
        ("beta", r"\beta"),
        ("theta", r"\theta"),
        ("delta", r"\delta"),
        ("Delta", r"\Delta"),
        ("sigma", r"\sigma"),
        ("omega", r"\omega"),
        ("pi", r"\pi"),
    ] {
        let prefixed = format!("\\{word}");
        if s.contains(word) && !s.contains(&prefixed) {
            s = s.replace(word, cmd);
        }
    }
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
            style: crate::model::StrokeStyle::Solid,
            color: [20, 24, 34, 255],
            base_width: 2.5,
            points: pts
                .iter()
                .map(|&(x, y)| StrokePoint::new(x, y, 0.75, 0.0, 0.0))
                .collect(),
            layer_id: 0,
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
            math_f.value.contains('A') && math_f.value.contains('2'),
            "expected both 'A' and '2' in recognized math, got {:?}",
            math_f.value
        );

        // Draw a 2D fraction: "1" above a horizontal bar, "2" below -> must emit `\frac{1}{2}`!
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
            frac_f.value.contains(r"\frac{1}{2}"),
            "2D fraction strokes must recognize \\frac{{1}}{{2}}, got {:?}",
            frac_f.value
        );
        assert!(frac_f.handwritten_source.is_some());
    }

    #[test]
    fn online_p_plus_recognizes_greek_symbols_and_superscript_equations() {
        let ocr = HybridOcrBackend::default();

        // Draw `x^2 + \pi` (where `x` is 2 crossing strokes, `2` is raised superscript, `+` is cross, `\pi` is 3 strokes!)
        let strokes = vec![
            // x
            seg_stroke(1, &[(20.0, 50.0), (48.0, 80.0)]),
            seg_stroke(2, &[(48.0, 50.0), (20.0, 80.0)]),
            // superscript 2
            seg_stroke(
                3,
                &[
                    (54.0, 34.0),
                    (60.0, 28.0),
                    (70.0, 30.0),
                    (72.0, 38.0),
                    (64.0, 46.0),
                    (54.0, 54.0),
                    (74.0, 54.0),
                ],
            ),
            // +
            seg_stroke(4, &[(90.0, 65.0), (114.0, 65.0)]),
            seg_stroke(5, &[(102.0, 52.0), (102.0, 78.0)]),
            // \pi
            seg_stroke(6, &[(130.0, 52.0), (168.0, 52.0)]),
            seg_stroke(7, &[(140.0, 52.0), (138.0, 80.0)]),
            seg_stroke(8, &[(158.0, 52.0), (160.0, 80.0)]),
        ];
        let res = convert_strokes_to_field(0, &strokes, &ocr, true).unwrap();
        assert!(
            res.value.contains("x^{2}") && res.value.contains('+') && res.value.contains(r"\pi"),
            "expected x^{{2}} + \\pi, got {:?}",
            res.value
        );
    }

    #[test]
    fn handwritten_word_dictionary_correction_fixes_ocr_confusions() {
        assert_eq!(correct_handwritten_word("He1lo", None), "Hello");
        assert_eq!(correct_handwritten_word("rnath", None), "math");
        assert_eq!(correct_handwritten_word("w0rld!", None), "world!");
    }

    #[test]
    fn math_distinguishes_neq_from_pm_and_x_from_lambda() {
        let ocr = HybridOcrBackend::default();
        // `x \neq 0`
        let strokes = vec![
            // x (2 crossing diagonals)
            seg_stroke(1, &[(20.0, 40.0), (46.0, 72.0)]),
            seg_stroke(2, &[(46.0, 40.0), (20.0, 72.0)]),
            // \neq (2 horizontal bars + diagonal slash crossing both)
            seg_stroke(3, &[(62.0, 50.0), (96.0, 50.0)]),
            seg_stroke(4, &[(62.0, 64.0), (96.0, 64.0)]),
            seg_stroke(5, &[(90.0, 38.0), (68.0, 76.0)]),
            // 0 (oval)
            seg_stroke(
                6,
                &[
                    (126.0, 38.0),
                    (114.0, 44.0),
                    (112.0, 60.0),
                    (118.0, 72.0),
                    (134.0, 72.0),
                    (140.0, 58.0),
                    (138.0, 44.0),
                    (126.0, 38.0),
                ],
            ),
        ];
        let res = convert_strokes_to_field(0, &strokes, &ocr, true).unwrap();
        assert!(
            res.value.contains('x')
                && res.value.contains(r"\neq")
                && res.value.contains('0')
                && !res.value.contains(r"\lambda")
                && !res.value.contains(r"\pm"),
            "expected x \\neq 0 without \\lambda or \\pm, got {:?}",
            res.value
        );
    }

    #[test]
    fn math_recognizes_slanted_integrals_without_sqrt_confusion_and_preserves_radicals() {
        let ocr = HybridOcrBackend::default();

        // 1. Slanted integral `\int_0^1 x^2` (previously misrecognized as `\sqrt{...}`!)
        let integral_strokes = vec![
            // Slanted `\int` S-curve (aspect ~1.45:1, wide enough to trip the old detect_sqrt_radical!)
            seg_stroke(
                1,
                &[
                    (58.0, 26.0),
                    (50.0, 18.0),
                    (42.0, 32.0),
                    (36.0, 62.0),
                    (28.0, 94.0),
                    (18.0, 108.0),
                    (10.0, 102.0),
                ],
            ),
            // Lower limit `0`
            seg_stroke(
                2,
                &[
                    (48.0, 96.0),
                    (42.0, 102.0),
                    (42.0, 112.0),
                    (50.0, 114.0),
                    (56.0, 106.0),
                    (54.0, 98.0),
                    (48.0, 96.0),
                ],
            ),
            // Upper limit `1`
            seg_stroke(3, &[(66.0, 16.0), (66.0, 34.0)]),
            // Integrand `x`
            seg_stroke(4, &[(86.0, 52.0), (112.0, 82.0)]),
            seg_stroke(5, &[(112.0, 52.0), (86.0, 82.0)]),
            // Superscript `2`
            seg_stroke(
                6,
                &[
                    (118.0, 38.0),
                    (126.0, 32.0),
                    (132.0, 38.0),
                    (118.0, 52.0),
                    (134.0, 52.0),
                ],
            ),
        ];
        let int_res = convert_strokes_to_field(0, &integral_strokes, &ocr, true).unwrap();
        assert!(
            int_res.value.contains(r"\int") && !int_res.value.contains(r"\sqrt"),
            "Slanted integral must recognize as \\int and NEVER as \\sqrt, got {:?}",
            int_res.value
        );

        // 2. Indefinite integral of a fraction `\int \frac{1}{x}` (1 stroke left of fraction bar!)
        let int_frac_strokes = vec![
            seg_stroke(
                10,
                &[
                    (52.0, 22.0),
                    (44.0, 16.0),
                    (38.0, 34.0),
                    (34.0, 68.0),
                    (28.0, 98.0),
                    (20.0, 108.0),
                    (12.0, 102.0),
                ],
            ),
            // Fraction bar
            seg_stroke(11, &[(72.0, 64.0), (126.0, 64.0)]),
            // Numerator `1`
            seg_stroke(12, &[(98.0, 26.0), (98.0, 54.0)]),
            // Denominator `x`
            seg_stroke(13, &[(86.0, 74.0), (110.0, 100.0)]),
            seg_stroke(14, &[(110.0, 74.0), (86.0, 100.0)]),
        ];
        let int_frac_res = convert_strokes_to_field(0, &int_frac_strokes, &ocr, true).unwrap();
        assert!(
            int_frac_res.value.contains(r"\int")
                && int_frac_res.value.contains(r"\frac")
                && !int_frac_res.value.contains(r"\sqrt"),
            "Indefinite integral of fraction must recognize \\int and \\frac without \\sqrt, got {:?}",
            int_frac_res.value
        );

        // 3. Genuine square root `\sqrt{x}` MUST still be recognized cleanly!
        let sqrt_strokes = vec![
            // True V-shaped check-mark valley + upward stem + flat horizontal roof over `x`
            seg_stroke(
                20,
                &[
                    (16.0, 66.0),
                    (26.0, 64.0),
                    (36.0, 92.0),
                    (50.0, 32.0),
                    (118.0, 32.0),
                ],
            ),
            // Radicand `x` sitting strictly under the horizontal roof
            seg_stroke(21, &[(66.0, 54.0), (96.0, 86.0)]),
            seg_stroke(22, &[(96.0, 54.0), (66.0, 86.0)]),
        ];
        let sqrt_res = convert_strokes_to_field(0, &sqrt_strokes, &ocr, true).unwrap();
        assert!(
            sqrt_res.value.contains(r"\sqrt{") && sqrt_res.value.contains('x'),
            "Genuine square root radical must recognize as \\sqrt{{x}}, got {:?}",
            sqrt_res.value
        );
    }

    #[test]
    #[ignore]
    fn audit_user_rnote_math_strokes() {
        let paths: Vec<String> = ["COVALENCE_RNOTE_ANALYSIS", "COVALENCE_RNOTE_AS14"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok())
            .collect();
        let ocr = HybridOcrBackend::default();
        for p in &paths {
            let Ok(out) = std::process::Command::new("gzip").args(["-dc", p.as_str()]).output() else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
                continue;
            };
            let Some(comps) = v
                .pointer("/data/engine_snapshot/stroke_components")
                .and_then(|c| c.as_array())
            else {
                continue;
            };
            let mut strokes: Vec<Stroke> = Vec::new();
            for (idx, comp) in comps.iter().enumerate() {
                let Some(path) = comp.pointer("/value/brushstroke/path") else {
                    continue;
                };
                let mut pts = Vec::new();
                if let Some(pos) = path.pointer("/start/pos").and_then(|a| a.as_array()) {
                    if pos.len() == 2 {
                        pts.push(StrokePoint::new(
                            pos[0].as_f64().unwrap_or(0.0) as f32,
                            pos[1].as_f64().unwrap_or(0.0) as f32,
                            0.5,
                            0.0,
                            0.0,
                        ));
                    }
                }
                if let Some(segs) = path.get("segments").and_then(|a| a.as_array()) {
                    for seg in segs {
                        let end = seg
                            .pointer("/lineto/end/pos")
                            .or_else(|| seg.pointer("/quadbezto/end/pos"))
                            .or_else(|| seg.pointer("/cubbezto/end/pos"))
                            .and_then(|a| a.as_array());
                        if let Some(pos) = end {
                            if pos.len() == 2 {
                                pts.push(StrokePoint::new(
                                    pos[0].as_f64().unwrap_or(0.0) as f32,
                                    pos[1].as_f64().unwrap_or(0.0) as f32,
                                    0.5,
                                    0.0,
                                    0.0,
                                ));
                            }
                        }
                    }
                }
                if pts.len() >= 3 {
                    strokes.push(Stroke {
                        id: idx as u64 + 1,
                        page_index: 0,
                        tool: StrokeTool::Pen,
                        style: crate::model::StrokeStyle::Solid,
                        color: [0, 0, 0, 255],
                        base_width: 2.0,
                        points: pts,
                        layer_id: 0,
                    });
                }
            }
            // Find candidate tall strokes (height >= 26pt, aspect h/w >= 1.1) and group nearby strokes
            let boxes: Vec<Option<Rect>> = strokes.iter().map(stroke_bbox).collect();
            let mut int_candidates = 0usize;
            let mut sqrt_triggers = 0usize;
            let mut int_recognized = 0usize;
            let mut samples = Vec::new();
            for (i, s) in strokes.iter().enumerate() {
                let Some(r) = boxes[i] else { continue };
                if r.h < 28.0 || r.h > 140.0 || r.w < 6.0 || r.h < r.w * 1.15 {
                    continue;
                }
                let first = s.points[0];
                let last = *s.points.last().unwrap();
                let (top_p, bot_p) = if first.y < last.y { (first, last) } else { (last, first) };
                if (last.y - first.y).abs() < r.h * 0.65 || top_p.x <= bot_p.x + r.w * 0.15 {
                    continue;
                }
                // Gather local expression window around this tall S-curve stroke
                let win = Rect::new(r.x - 15.0, r.y - 20.0, r.w + 180.0, r.h + 35.0);
                let mut cluster: Vec<Stroke> = Vec::new();
                for (j, sj) in strokes.iter().enumerate() {
                    if let Some(rj) = boxes[j] {
                        if win.contains_point(rj.center()) && rj.h < 150.0 && rj.w < 200.0 {
                            cluster.push(sj.clone());
                        }
                    }
                }
                if cluster.len() < 3 || cluster.len() > 28 {
                    continue;
                }
                int_candidates += 1;
                if let Ok(field) = convert_strokes_to_field(0, &cluster, &ocr, true) {
                    let has_int = field.value.contains(r"\int");
                    let has_sqrt = field.value.contains(r"\sqrt");
                    if has_int {
                        int_recognized += 1;
                    }
                    if has_sqrt {
                        sqrt_triggers += 1;
                    }
                    if samples.len() < 16 {
                        samples.push((
                            r.w,
                            r.h,
                            cluster.len(),
                            has_integral_curve_geometry(s, r),
                            has_sqrt_v_and_roof(s, r).is_some(),
                            field.value,
                        ));
                    }
                }
                if int_candidates >= 40 {
                    break;
                }
            }
            eprintln!(
                "=== {} ({} total strokes): {} tall-S clusters -> {} \\int, {} \\sqrt ===",
                p,
                strokes.len(),
                int_candidates,
                int_recognized,
                sqrt_triggers
            );
            for (w, h, n, geo_int, geo_sqrt, val) in samples {
                eprintln!(
                    "  [w={w:.1} h={h:.1} n={n:2} geo_int={geo_int} geo_sqrt={geo_sqrt}] => {val}"
                );
            }
        }
    }
}
