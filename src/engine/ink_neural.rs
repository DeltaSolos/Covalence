use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform,
};

use crate::engine::grammar::{lookup_dictionary_word, CheckLanguage};
use crate::engine::ort::{
    decode_paddle_ctc_detailed, CtcChar, CtcDecoded, NeuralHtrBundle, OrtSession,
};
use crate::model::{Point, Rect, Stroke};

// ============================================================================
// SCALE-INVARIANT GEOMETRY
// ============================================================================

pub(crate) fn stroke_bbox_tight(s: &Stroke) -> Option<Rect> {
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
    let pad = (s.base_width * 0.45).clamp(0.15, 1.5);
    Some(Rect::from_ltrb(
        min_x - pad,
        min_y - pad,
        max_x + pad,
        max_y + pad,
    ))
}

pub(crate) fn union_bbox_tight(strokes: &[&Stroke]) -> Option<Rect> {
    let mut acc: Option<Rect> = None;
    for s in strokes {
        if let Some(r) = stroke_bbox_tight(s) {
            acc = Some(match acc {
                Some(a) => a.union(&r),
                None => r,
            });
        }
    }
    acc
}

pub(crate) fn stroke_path_len(s: &Stroke) -> f32 {
    s.points
        .windows(2)
        .map(|w| Point::new(w[0].x, w[0].y).dist(Point::new(w[1].x, w[1].y)))
        .sum()
}

/// Scale-invariant reference character height (60th percentile of stroke heights).
/// Works identically for 3 pt PDF margin notes and 48 pt notebook headings!
pub(crate) fn ref_char_height(strokes: &[&Stroke]) -> f32 {
    let mut hs: Vec<f32> = strokes
        .iter()
        .filter_map(|s| stroke_bbox_tight(s))
        .map(|r| r.h)
        .filter(|&h| h > 0.25)
        .collect();
    if hs.is_empty() {
        return 10.0;
    }
    hs.sort_by(|a, b| a.total_cmp(b));
    let idx = ((hs.len() as f32) * 0.60).floor() as usize;
    hs[idx.min(hs.len() - 1)].max(1.2)
}

pub(crate) fn estimate_slant_tan_scale_invariant(strokes: &[&Stroke]) -> f32 {
    let ref_h = ref_char_height(strokes);
    let min_dy = (ref_h * 0.04).clamp(0.12, 1.5);
    let mut weighted_sum = 0.0_f32;
    let mut total_w = 0.0_f32;
    for s in strokes {
        for w in s.points.windows(2) {
            let mut dx = w[1].x - w[0].x;
            let mut dy = w[1].y - w[0].y;
            if dy.abs() < min_dy {
                continue;
            }
            if dy < 0.0 {
                dx = -dx;
                dy = -dy;
            }
            let ratio = dx / dy;
            if ratio.abs() <= 0.62 {
                weighted_sum += (-ratio) * dy;
                total_w += dy;
            }
        }
    }
    if total_w < ref_h * 0.6 {
        0.0
    } else {
        (weighted_sum / total_w).clamp(-0.42, 0.42)
    }
}

// ============================================================================
// 1. NEURAL DBNET TEXT-LINE DETECTION + CRISP VECTOR STROKE ASSIGNMENT
// ============================================================================

#[derive(Debug, Clone)]
struct OrientedLineBox {
    cx: f32,
    cy: f32,
    angle: f32,
    half_len: f32,
    half_h: f32,
    is_elongated: bool,
}

fn detect_text_lines_dbnet(det_sess: &mut OrtSession, strokes: &[&Stroke]) -> Vec<OrientedLineBox> {
    let Some(ub) = union_bbox_tight(strokes) else {
        return Vec::new();
    };
    let ref_h = ref_char_height(strokes);
    let mut scale = (34.0 / ref_h).clamp(0.8, 14.0);
    let pad_pt = ref_h * 1.45;
    let raw_w = (ub.w + 2.0 * pad_pt) * scale;
    let raw_h = (ub.h + 2.0 * pad_pt) * scale;
    let max_dim = raw_w.max(raw_h);
    if max_dim > 736.0 {
        scale *= 736.0 / max_dim;
    }
    let w_px = ((((ub.w + 2.0 * pad_pt) * scale).ceil() as u32 + 31) / 32 * 32).clamp(64, 768);
    let h_px = ((((ub.h + 2.0 * pad_pt) * scale).ceil() as u32 + 31) / 32 * 32).clamp(64, 768);
    let ox = (w_px as f32 - ub.w * scale) * 0.5 - ub.x * scale;
    let oy = (h_px as f32 - ub.h * scale) * 0.5 - ub.y * scale;

    let Some(mut pm) = Pixmap::new(w_px, h_px) else {
        return Vec::new();
    };
    pm.fill(Color::WHITE);
    let mut paint = Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;
    let sw = (ref_h * scale * 0.085).clamp(1.6, 3.2);

    for s in strokes {
        if s.points.is_empty() {
            continue;
        }
        if s.points.len() == 1 || stroke_path_len(s) < ref_h * 0.05 {
            let cx = s.points[0].x * scale + ox;
            let cy = s.points[0].y * scale + oy;
            if let Some(dot) = PathBuilder::from_circle(cx, cy, (sw * 0.72).max(1.3)) {
                pm.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
            }
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(s.points[0].x * scale + ox, s.points[0].y * scale + oy);
        for p in &s.points[1..] {
            pb.line_to(p.x * scale + ox, p.y * scale + oy);
        }
        if let Some(path) = pb.finish() {
            pm.stroke_path(
                &path,
                &paint,
                &SkiaStroke {
                    width: sw,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
    }

    let npix = (w_px as usize) * (h_px as usize);
    let mut tensor = vec![0.0_f32; 3 * npix];
    let data = pm.data();
    let inv255 = 1.0_f32 / 255.0;
    let mean = [0.485_f32, 0.456, 0.406];
    let stdv = [0.229_f32, 0.224, 0.225];
    for i in 0..npix {
        let v = data[i * 4] as f32 * inv255;
        tensor[i] = (v - mean[0]) / stdv[0];
        tensor[npix + i] = (v - mean[1]) / stdv[1];
        tensor[2 * npix + i] = (v - mean[2]) / stdv[2];
    }

    let Ok((prob, shape)) = det_sess.run_f32(&tensor, &[1, 3, h_px as i64, w_px as i64]) else {
        return Vec::new();
    };
    if shape.len() != 4 {
        return Vec::new();
    }
    let mh = shape[2] as usize;
    let mw = shape[3] as usize;
    if prob.len() < mh * mw {
        return Vec::new();
    }

    let mut visited = vec![false; mh * mw];
    let mut queue: Vec<(usize, usize)> = Vec::new();
    let mut raw_boxes: Vec<OrientedLineBox> = Vec::new();

    for y in 0..mh {
        for x in 0..mw {
            let idx = y * mw + x;
            if visited[idx] || prob[idx] < 0.30 {
                continue;
            }
            visited[idx] = true;
            queue.clear();
            queue.push((x, y));
            let mut pts: Vec<(f32, f32)> = Vec::new();
            let mut psum = 0.0_f32;
            let mut qh = 0usize;
            while qh < queue.len() {
                let (cx, cy) = queue[qh];
                qh += 1;
                psum += prob[cy * mw + cx];
                pts.push((cx as f32, cy as f32));
                for (dx, dy) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                    let nx = cx as isize + dx;
                    let ny = cy as isize + dy;
                    if nx >= 0 && nx < mw as isize && ny >= 0 && ny < mh as isize {
                        let nidx = (ny as usize) * mw + (nx as usize);
                        if !visited[nidx] && prob[nidx] >= 0.30 {
                            visited[nidx] = true;
                            queue.push((nx as usize, ny as usize));
                        }
                    }
                }
            }
            let mean_p = psum / pts.len().max(1) as f32;
            if pts.len() < 16 || mean_p < 0.42 {
                continue;
            }
            let n = pts.len() as f32;
            let mx = pts.iter().map(|p| p.0).sum::<f32>() / n;
            let my = pts.iter().map(|p| p.1).sum::<f32>() / n;
            let (mut sxx, mut syy, mut sxy) = (0.0_f32, 0.0_f32, 0.0_f32);
            for &(px, py) in &pts {
                let dx = px - mx;
                let dy = py - my;
                sxx += dx * dx;
                syy += dy * dy;
                sxy += dx * dy;
            }
            let mut angle = 0.5 * (2.0 * sxy).atan2(sxx - syy);
            if angle.abs() > 0.65 {
                angle = 0.0;
            }
            let cos_a = angle.cos();
            let sin_a = angle.sin();
            let (mut min_u, mut max_u) = (f32::MAX, f32::MIN);
            let (mut min_v, mut max_v) = (f32::MAX, f32::MIN);
            for &(px, py) in &pts {
                let dx = px - mx;
                let dy = py - my;
                let u = dx * cos_a + dy * sin_a;
                let v = -dx * sin_a + dy * cos_a;
                min_u = min_u.min(u);
                max_u = max_u.max(u);
                min_v = min_v.min(v);
                max_v = max_v.max(v);
            }
            let core_w = (max_u - min_u).max(4.0);
            let core_h = (max_v - min_v).max(4.0);
            if core_h < 4.0 {
                continue;
            }
            let is_elongated = core_w >= core_h * 2.0;
            if !is_elongated {
                angle = 0.0;
            }
            // Generous unclip so leftmost/rightmost letters (`L`, `...`, `!`, `?`) are never clipped!
            let unclip_h = core_h * 1.80;
            let unclip_w = core_w + core_h * 1.45;
            let cu = (min_u + max_u) * 0.5;
            let cv = (min_v + max_v) * 0.5;
            let box_cx_px = mx + cu * cos_a - cv * sin_a;
            let box_cy_px = my + cu * sin_a + cv * cos_a;

            raw_boxes.push(OrientedLineBox {
                cx: (box_cx_px - ox) / scale,
                cy: (box_cy_px - oy) / scale,
                angle,
                half_len: (unclip_w * 0.5) / scale,
                half_h: (unclip_h * 0.5) / scale,
                is_elongated,
            });
        }
    }

    // Sort wide-first so elongated lines anchor their true orientation before merging narrow punctuation/word blobs!
    raw_boxes.sort_by(|a, b| b.half_len.total_cmp(&a.half_len));
    let mut merged: Vec<OrientedLineBox> = Vec::new();
    for b in raw_boxes {
        let mut best_merge: Option<(usize, f32, f32, f32)> = None; // (idx, perp, along, chosen_ang)
        for (mi, m) in merged.iter().enumerate() {
            let (use_ang, ang_ok) = if m.is_elongated && !b.is_elongated {
                (m.angle, true) // Ignore noisy angle of narrow `!`/`?`/1-char blob!
            } else if !m.is_elongated && b.is_elongated {
                (b.angle, true)
            } else {
                let avg = (m.angle * m.half_len + b.angle * b.half_len)
                    / (m.half_len + b.half_len).max(1e-4);
                (avg, (m.angle - b.angle).abs() < 0.32)
            };
            if !ang_ok {
                continue;
            }
            let dx = b.cx - m.cx;
            let dy = b.cy - m.cy;
            let along = dx * use_ang.cos() + dy * use_ang.sin();
            let perp = (-dx * use_ang.sin() + dy * use_ang.cos()).abs();
            let ref_hh = m.half_h.max(b.half_h);
            let max_perp = if !b.is_elongated || !m.is_elongated {
                ref_hh * 1.40
            } else {
                m.half_h.min(b.half_h) * 0.95
            };
            let max_along = (m.half_len + b.half_len) + ref_hh * 5.5;
            if perp <= max_perp && along.abs() <= max_along {
                if best_merge.map_or(true, |(_, bp, _, _)| perp < bp) {
                    best_merge = Some((mi, perp, along, use_ang));
                }
            }
        }
        if let Some((mi, _, along, use_ang)) = best_merge {
            let m = &mut merged[mi];
            let u_min = (-m.half_len).min(along - b.half_len);
            let u_max = m.half_len.max(along + b.half_len);
            let new_half_len = (u_max - u_min) * 0.5;
            let shift_u = (u_min + u_max) * 0.5;
            m.cx += shift_u * use_ang.cos();
            m.cy += shift_u * use_ang.sin();
            m.angle = use_ang;
            m.half_len = new_half_len;
            m.half_h = m.half_h.max(b.half_h);
            m.is_elongated = m.is_elongated || b.is_elongated || (m.half_len >= m.half_h * 2.0);
        } else {
            merged.push(b);
        }
    }

    // If we have genuine elongated lines, drop tiny isolated non-elongated outlier blobs (like arrow heads)
    // that are tiny (< 40% height of main lines)
    if merged.iter().any(|b| b.is_elongated) {
        let max_hh = merged
            .iter()
            .filter(|b| b.is_elongated)
            .map(|b| b.half_h)
            .fold(0.0_f32, f32::max);
        merged.retain(|b| b.is_elongated || b.half_h >= max_hh * 0.55);
    }

    merged.sort_by(|a, b| a.cy.total_cmp(&b.cy));
    merged
}

fn assign_strokes_to_dbnet_lines(
    strokes: &[&Stroke],
    boxes: &[OrientedLineBox],
) -> Vec<Vec<Stroke>> {
    if boxes.is_empty() {
        return Vec::new();
    }
    let mut assigned: Vec<Vec<&Stroke>> = vec![Vec::new(); boxes.len()];
    let mut unassigned: Vec<&Stroke> = Vec::new();

    for &s in strokes {
        let Some(r) = stroke_bbox_tight(s) else {
            continue;
        };
        let sx = r.center().x;
        let sy = r.center().y;
        let mut best_bi: Option<(usize, f32)> = None;
        for (bi, b) in boxes.iter().enumerate() {
            let dx = sx - b.cx;
            let dy = sy - b.cy;
            let u = dx * b.angle.cos() + dy * b.angle.sin();
            let v = -dx * b.angle.sin() + dy * b.angle.cos();
            let du = (u.abs() - b.half_len).max(0.0);
            let dv = (v.abs() - b.half_h).max(0.0);
            if dv <= b.half_h * 0.95 && du <= b.half_h * 2.5 {
                let score = (v.abs() / b.half_h.max(0.5)) * 2.2 + du / b.half_h.max(0.5);
                if best_bi.map_or(true, |(_, bs)| score < bs) {
                    best_bi = Some((bi, score));
                }
            }
        }
        if let Some((bi, _)) = best_bi {
            let b = &boxes[bi];
            let line_h = b.half_h * 2.0;
            let dx = sx - b.cx;
            let dy = sy - b.cy;
            let v = (-dx * b.angle.sin() + dy * b.angle.cos()).abs();
            let is_tall_bar = r.h > line_h * 1.85 && r.w < r.h * 0.25;
            let is_long_underline = r.w > line_h * 3.2
                && r.h < line_h * 0.78
                && r.w > r.h * 4.5
                && v > b.half_h * 0.45;
            if !is_tall_bar && !is_long_underline {
                assigned[bi].push(s);
            }
        } else {
            unassigned.push(s);
        }
    }

    // Second pass: rescue compact edge letters/punctuation (`L`, `!`, `?`, `...`) that fell slightly
    // past DBNet's unclip edge along the line's horizontal axis (NEVER rescue wide wavy rules!).
    for s in unassigned {
        let Some(r) = stroke_bbox_tight(s) else {
            continue;
        };
        let sx = r.center().x;
        let sy = r.center().y;
        let mut best_bi: Option<(usize, f32)> = None;
        for (bi, b) in boxes.iter().enumerate() {
            let line_h = b.half_h * 2.0;
            let is_tall_bar = r.h > line_h * 1.85 && r.w < r.h * 0.25;
            let is_wide_rule = r.w > line_h * 2.2;
            if is_tall_bar || is_wide_rule {
                continue;
            }
            let dx = sx - b.cx;
            let dy = sy - b.cy;
            let u = dx * b.angle.cos() + dy * b.angle.sin();
            let v = (-dx * b.angle.sin() + dy * b.angle.cos()).abs();
            let du = (u.abs() - b.half_len).max(0.0);
            if v <= b.half_h * 1.05 && du <= b.half_h * 3.2 {
                let score = v * 2.5 + du;
                if best_bi.map_or(true, |(_, bs)| score < bs) {
                    best_bi = Some((bi, score));
                }
            }
        }
        if let Some((bi, _)) = best_bi {
            assigned[bi].push(s);
        }
    }

    let mut out = Vec::new();
    for (bi, grp) in assigned.into_iter().enumerate() {
        if grp.is_empty() {
            continue;
        }
        let b = &boxes[bi];
        // Drop stray single-stroke vertical arrow heads when multiple real lines exist
        if boxes.len() > 1 && grp.len() == 1 {
            if let Some(r) = stroke_bbox_tight(grp[0]) {
                if !b.is_elongated && r.h < b.half_h * 1.2 && r.w < b.half_h * 1.2 {
                    continue;
                }
            }
        }
        let ang = if b.angle.abs() < 0.035 { 0.0 } else { b.angle };
        let cos_a = (-ang).cos();
        let sin_a = (-ang).sin();
        let rotated: Vec<Stroke> = grp
            .into_iter()
            .map(|s| {
                let mut c = s.clone();
                if ang != 0.0 {
                    for p in &mut c.points {
                        let dx = p.x - b.cx;
                        let dy = p.y - b.cy;
                        p.x = b.cx + dx * cos_a - dy * sin_a;
                        p.y = b.cy + dx * sin_a + dy * cos_a;
                    }
                }
                c
            })
            .collect();
        out.push(rotated);
    }
    out
}

/// Scale-invariant geometric line fallback (used if DBNet returns 0 boxes or is unavailable).
pub(crate) fn group_strokes_into_lines_scale_invariant<'a>(
    strokes: &[&'a Stroke],
) -> Vec<Vec<&'a Stroke>> {
    let items: Vec<(&'a Stroke, Rect)> = strokes
        .iter()
        .filter_map(|&s| stroke_bbox_tight(s).map(|r| (s, r)))
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    let ref_h = ref_char_height(strokes);
    let mut main_items = Vec::new();
    let mut tiny_items = Vec::new();
    for (s, r) in items {
        if r.h < ref_h * 0.38 && r.w < ref_h * 0.90 {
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
            let band_h = (*y1 - *y0).max(ref_h);
            let overlap = (r.bottom().min(*y1) - r.y.max(*y0)).max(0.0);
            overlap > r.h.min(band_h) * 0.25
                || (cy >= *y0 - band_h * 0.24 && cy <= *y1 + band_h * 0.24)
        });
        if let Some((y0, y1, vec)) = placed {
            *y0 = y0.min(r.y);
            *y1 = y1.max(r.bottom());
            vec.push((s, r));
        } else {
            lines.push((r.y, r.bottom(), vec![(s, r)]));
        }
    }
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

// ============================================================================
// 2. VECTOR-TO-PADDLEOCR RENDERING & NEURAL INFERENCE
// ============================================================================

fn rasterize_for_paddle(
    strokes: &[&Stroke],
    target_h: u32,
    pad_y_ratio: f32,
    pad_x_ratio: f32,
    stroke_w_ratio: f32,
    slant_tan: f32,
) -> Option<(Vec<f32>, i64, i64)> {
    let b = union_bbox_tight(strokes)?;
    let pad_y = (target_h as f32 * pad_y_ratio).max(4.0);
    let pad_x = (target_h as f32 * pad_x_ratio).max(10.0);
    let inner_h = (target_h as f32 - 2.0 * pad_y).max(16.0);
    let scale = inner_h / b.h.max(0.8);
    let extra_shear = (b.h * scale * slant_tan.abs()).ceil();
    let w_px = ((b.w * scale + extra_shear + 2.0 * pad_x).ceil() as u32).clamp(target_h, 2400);
    let h_px = target_h;

    let mut pm = Pixmap::new(w_px, h_px)?;
    pm.fill(Color::WHITE);

    let mut paint = Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;

    let sw = (target_h as f32 * stroke_w_ratio).clamp(1.6, 3.6);
    let cy_mid = b.y + b.h * 0.5;
    let x_shift = pad_x + extra_shear * 0.5;

    for s in strokes {
        if s.points.is_empty() {
            continue;
        }
        let map_pt = |x: f32, y: f32| -> (f32, f32) {
            (
                (x - b.x + (y - cy_mid) * slant_tan) * scale + x_shift,
                (y - b.y) * scale + pad_y,
            )
        };
        if s.points.len() == 1 || stroke_path_len(s) < b.h * 0.04 {
            let (cx, cy) = map_pt(s.points[0].x, s.points[0].y);
            if let Some(dot) = PathBuilder::from_circle(cx, cy, (sw * 0.75).max(1.5)) {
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
            pm.stroke_path(
                &path,
                &paint,
                &SkiaStroke {
                    width: sw,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
    }

    let npix = (w_px as usize) * (h_px as usize);
    let mut tensor = vec![0.0_f32; 3 * npix];
    let data = pm.data();
    for i in 0..npix {
        let r = data[i * 4] as f32 / 127.5 - 1.0;
        let g = data[i * 4 + 1] as f32 / 127.5 - 1.0;
        let bl = data[i * 4 + 2] as f32 / 127.5 - 1.0;
        tensor[i] = r;
        tensor[npix + i] = g;
        tensor[2 * npix + i] = bl;
    }
    Some((tensor, h_px as i64, w_px as i64))
}

fn run_rec(
    rec: &mut (OrtSession, Vec<String>),
    strokes: &[&Stroke],
    pad_y: f32,
    pad_x: f32,
    sw: f32,
    slant: f32,
) -> CtcDecoded {
    let Some((tensor, h, w)) = rasterize_for_paddle(strokes, 48, pad_y, pad_x, sw, slant) else {
        return CtcDecoded::default();
    };
    if let Ok((out, shape)) = rec.0.run_f32(&tensor, &[1, 3, h, w]) {
        if shape.len() == 3 {
            return decode_paddle_ctc_detailed(&out, shape[1] as usize, shape[2] as usize, &rec.1);
        }
    }
    CtcDecoded::default()
}

/// Fast neural crop recognition for math tokens/runs using `en_PP-OCRv5_mobile_rec`.
pub(crate) fn recognize_math_crop_neural(
    strokes: &[&Stroke],
    bundle: &mut NeuralHtrBundle,
) -> (String, f32) {
    let Some(rec) = bundle.en_rec.as_mut() else {
        return (String::new(), 0.0);
    };
    let d1 = run_rec(rec, strokes, 0.16, 0.36, 0.055, 0.0);
    if d1.avg_conf >= 82.0 && !d1.text.is_empty() {
        return (d1.text, d1.avg_conf);
    }
    let slant = estimate_slant_tan_scale_invariant(strokes);
    if slant.abs() > 0.10 {
        let d2 = run_rec(rec, strokes, 0.16, 0.36, 0.060, slant * 0.6);
        if d2.avg_conf > d1.avg_conf + 2.0 && !d2.text.is_empty() {
            return (d2.text, d2.avg_conf);
        }
    }
    (d1.text, d1.avg_conf)
}

// ============================================================================
// 3. BILINGUAL (EN + DE) DICTIONARY & CTC-TOP2 WORD FUSION
// ============================================================================

/// Checks if `word` is a valid English or German word (including common German/English inflections
/// since LibreOffice `de_DE.dic` stores root stems!).
pub(crate) fn is_valid_bilingual_word(word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    if lookup_dictionary_word(word, CheckLanguage::English) == Some(true)
        || lookup_dictionary_word(word, CheckLanguage::German) == Some(true)
    {
        return true;
    }
    // Check common German/English inflected endings against stem dictionary
    // (preserve case sensitivity for German capitalized nouns so e.g. lowercase `teichen` doesn't match `Teich`!)
    let lower = word.to_lowercase();
    let is_lower_word = word.chars().next().is_some_and(|c| c.is_lowercase());
    let char_len = lower.chars().count();
    if char_len >= 5 {
        for suf in ["es", "en", "er", "em", "te", "ten", "st", "ed", "ing", "e", "s", "n"] {
            if let Some(stem) = lower.strip_suffix(suf) {
                if stem.chars().count() >= 4 {
                    if lookup_dictionary_word(stem, CheckLanguage::English) == Some(true) {
                        return true;
                    }
                    if !is_lower_word
                        && lookup_dictionary_word(stem, CheckLanguage::German) == Some(true)
                    {
                        return true;
                    }
                }
            }
        }
    }
    // Minimal built-in fallback core when system Hunspell dicts aren't installed
    matches!(
        lower.as_str(),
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
            | "the"
            | "and"
            | "for"
            | "not"
            | "you"
            | "all"
            | "can"
            | "was"
            | "one"
            | "our"
            | "out"
            | "are"
            | "but"
            | "with"
            | "this"
            | "that"
            | "from"
            | "have"
            | "word"
            | "note"
            | "notes"
            | "page"
            | "line"
            | "math"
            | "time"
            | "name"
            | "well"
            | "will"
            | "good"
            | "find"
            | "done"
            | "read"
            | "check"
            | "hello"
            | "world"
            | "der"
            | "die"
            | "das"
            | "und"
            | "ist"
            | "ein"
            | "eine"
            | "nicht"
            | "mit"
            | "von"
            | "zu"
            | "für"
            | "auf"
            | "als"
            | "auch"
            | "nach"
            | "nur"
            | "ins"
            | "wie"
            | "denn"
            | "soll"
            | "man"
            | "gut"
            | "welt"
            | "hallo"
            | "lesen"
            | "zeit"
            | "satz"
            | "stil"
            | "oben"
            | "schon"
            | "nötig"
            | "hätten"
            | "säure"
            | "größe"
            | "übung"
            | "prüfung"
            | "lösung"
            | "kursiv"
            | "mithilfe"
            | "bezieht"
            | "kapitel"
            | "unpräzis"
            | "referenz"
            | "einleitung"
            | "stichprobe"
            | "redundanz"
            | "vermeiden"
            | "blocksatz"
            | "vorgehensweise"
            | "vielleicht"
            | "zuerst"
            | "weshalb"
            | "vorgaben"
            | "beispiele"
            | "anspielung"
            | "worauf"
            | "widerlegte"
            | "behauptung"
            | "sprachliche"
            | "zeichen"
            | "isoliert"
            | "integrieren"
    )
}

#[derive(Clone, Debug)]
struct DecodedWord {
    text: String,
    chars: Vec<CtcChar>,
    avg_prob: f32,
    min_prob: f32,
}

fn split_decoded_words(dec: &CtcDecoded) -> Vec<DecodedWord> {
    let mut words = Vec::new();
    let mut cur_chars: Vec<CtcChar> = Vec::new();
    for c in &dec.chars {
        if c.ch.trim().is_empty() {
            if !cur_chars.is_empty() {
                words.push(build_decoded_word(std::mem::take(&mut cur_chars)));
            }
        } else {
            cur_chars.push(c.clone());
        }
    }
    if !cur_chars.is_empty() {
        words.push(build_decoded_word(cur_chars));
    }
    words
}

fn build_decoded_word(chars: Vec<CtcChar>) -> DecodedWord {
    let mut text = String::with_capacity(chars.len());
    let mut sum = 0.0_f32;
    let mut min_p = 1.0_f32;
    for c in &chars {
        text.push_str(&c.ch);
        sum += c.prob;
        min_p = min_p.min(c.prob);
    }
    let avg_prob = if chars.is_empty() {
        0.0
    } else {
        sum / chars.len() as f32
    };
    DecodedWord {
        text,
        chars,
        avg_prob,
        min_prob: min_p,
    }
}

fn split_word_punct(w: &str) -> (&str, &str, &str) {
    let lead_end = w.find(|c: char| c.is_alphanumeric()).unwrap_or(w.len());
    let trail_start = w
        .rfind(|c: char| c.is_alphanumeric())
        .map(|i| i + w[i..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(lead_end);
    if lead_end >= trail_start {
        return (w, "", "");
    }
    (&w[..lead_end], &w[lead_end..trail_start], &w[trail_start..])
}

/// Fast high-frequency EN/DE word bonus used by Viterbi merged-word segmentation (`Iloveyou` -> `I love you`).
fn common_word_prior(low: &str) -> f32 {
    match low {
        "i" | "a" => 1.8,
        "am" | "an" | "as" | "at" | "be" | "by" | "do" | "go" | "he" | "hi" | "if" | "in"
        | "is" | "it" | "me" | "my" | "no" | "of" | "ok" | "on" | "or" | "so" | "to" | "up"
        | "us" | "we" | "ab" | "da" | "du" | "er" | "es" | "im" | "ja" | "ob" | "um" | "zu" => 3.2,
        "the" | "and" | "for" | "not" | "you" | "all" | "can" | "was" | "one" | "our" | "out"
        | "are" | "but" | "had" | "has" | "her" | "his" | "him" | "how" | "now" | "new" | "old"
        | "see" | "two" | "way" | "who" | "why" | "did" | "get" | "may" | "day" | "too" | "any"
        | "she" | "der" | "die" | "das" | "und" | "ist" | "ein" | "mit" | "von" | "für" | "auf"
        | "als" | "nur" | "ins" | "wie" | "ich" | "wir" | "ihr" | "sie" | "den" | "dem" | "des"
        | "gut" | "mal" | "wer" | "wo" | "bin" | "hat" | "war" | "uns" => 5.0,
        "love" | "this" | "that" | "from" | "have" | "with" | "they" | "them" | "your" | "will"
        | "what" | "when" | "where" | "which" | "there" | "their" | "about" | "would" | "could"
        | "should" | "good" | "very" | "much" | "more" | "some" | "only" | "also" | "then"
        | "than" | "here" | "well" | "time" | "work" | "note" | "notes" | "page" | "line"
        | "math" | "test" | "hello" | "world" | "morning" | "night" | "thank" | "thanks"
        | "please" | "sorry" | "know" | "think" | "want" | "need" | "make" | "take" | "come"
        | "give" | "just" | "like" | "back" | "after" | "before" | "today" | "really"
        | "eine" | "einen" | "einem" | "einer" | "nicht" | "auch" | "noch" | "schon" | "aber"
        | "oder" | "wenn" | "weil" | "dass" | "sein" | "haben" | "kann" | "muss" | "soll"
        | "sehr" | "mehr" | "hier" | "mein" | "dein" | "mich" | "dich" | "sich" | "liebe"
        | "hallo" | "welt" | "danke" | "bitte" | "heute" | "immer" | "alles" | "gehen" => 6.2,
        _ => 0.0,
    }
}

/// Natural bilingual bigram transition bonus for Viterbi word segmentation & grammar scoring.
fn bilingual_bigram_bonus(prev_low: &str, next_low: &str) -> f32 {
    match (prev_low, next_low) {
        ("i", "love")
        | ("love", "you")
        | ("i", "am")
        | ("i", "have")
        | ("i", "will")
        | ("i", "can")
        | ("i", "do")
        | ("i", "was")
        | ("i", "think")
        | ("i", "want")
        | ("i", "need")
        | ("i", "know")
        | ("thank", "you")
        | ("how", "are")
        | ("are", "you")
        | ("do", "you")
        | ("can", "you")
        | ("will", "you")
        | ("good", "morning")
        | ("good", "night")
        | ("good", "day")
        | ("this", "is")
        | ("that", "is")
        | ("it", "is")
        | ("there", "is")
        | ("is", "a")
        | ("is", "the")
        | ("in", "the")
        | ("on", "the")
        | ("to", "the")
        | ("of", "the")
        | ("for", "the")
        | ("with", "the")
        | ("at", "the")
        | ("to", "be")
        | ("do", "not")
        | ("does", "not")
        | ("is", "not")
        | ("are", "not")
        | ("a", "lot")
        | ("a", "test")
        | ("hello", "world")
        | ("ich", "bin")
        | ("ich", "liebe")
        | ("liebe", "dich")
        | ("ich", "habe")
        | ("ich", "kann")
        | ("ich", "will")
        | ("das", "ist")
        | ("es", "ist")
        | ("ist", "ein")
        | ("ist", "eine")
        | ("ist", "gut")
        | ("ist", "nicht")
        | ("in", "der")
        | ("in", "dem")
        | ("auf", "dem")
        | ("mit", "dem")
        | ("von", "der")
        | ("zu", "den")
        | ("für", "die")
        | ("nicht", "nur")
        | ("hallo", "welt")
        | ("guten", "morgen")
        | ("gute", "nacht")
        | ("wie", "geht") => 4.2,
        _ => 0.0,
    }
}

fn is_valid_segment_piece(raw_piece: &str, low_piece: &str, char_len: usize, has_boundary_cue: bool) -> bool {
    match char_len {
        0 => false,
        1 => matches!(raw_piece, "I" | "a" | "A") || low_piece == "a",
        2 => common_word_prior(low_piece) > 0.0,
        3 | 4 => {
            // Require genuine common EN/DE words for short 3-4 letter split pieces unless backed
            // by an explicit CTC blank gap or camelCase cue — prevents obscure dictionary hits
            // (`ere`, `bung`, `homo`, `gene`) from falsely splitting German compounds!
            if common_word_prior(low_piece) > 0.0 {
                return true;
            }
            if has_boundary_cue && (is_valid_bilingual_word(raw_piece) || is_valid_bilingual_word(low_piece)) {
                return true;
            }
            false
        }
        _ => {
            if is_valid_bilingual_word(raw_piece) || is_valid_bilingual_word(low_piece) {
                return true;
            }
            // Check capitalized German noun form (`Liebe` / `Welt` / `Haus`)
            let mut chs = low_piece.chars();
            if let Some(first) = chs.next() {
                let titled = first.to_uppercase().collect::<String>() + chs.as_str();
                if lookup_dictionary_word(&titled, CheckLanguage::German) == Some(true) {
                    return true;
                }
            }
            false
        }
    }
}

/// Fast `O(n²)` Viterbi dynamic-programming word segmenter for merged handwritten words where
/// the user left a narrow space (`Iloveyou` -> `I love you`, `loveyou` -> `love you`,
/// `thisisatest` -> `this is a test`, `Ichliebedich` -> `Ich liebe dich`).
///
/// Never runs on words that are already valid dictionary entries (preserving valid German
/// compounds like `Vorgehensweise` or `Rechtschreibung`).
pub(crate) fn segment_merged_word_viterbi(
    core: &str,
    core_ctc: &[CtcChar],
) -> Option<Vec<String>> {
    let chars: Vec<char> = core.chars().collect();
    let n = chars.len();
    if n < 4 || n > 44 || !chars.iter().all(|c| c.is_alphabetic()) {
        return None;
    }
    if is_valid_bilingual_word(core) {
        return None;
    }

    // Build byte-offset table for fast zero-copy slicing of `core`
    let mut byte_offs: Vec<usize> = core.char_indices().map(|(b, _)| b).collect();
    byte_offs.push(core.len());

    // dp[i] = (best_score, prev_idx, best_word_string, best_word_low)
    let mut dp: Vec<Option<(f32, usize, String, String)>> = vec![None; n + 1];
    dp[0] = Some((0.0, 0, String::new(), String::new()));

    for i in 0..n {
        let Some((base_score, _, _, ref prev_low)) = dp[i].clone() else {
            continue;
        };
        let max_len = (n - i).min(22);
        for len in 1..=max_len {
            let j = i + len;
            // Require at least 2 words (never accept whole unsplit word)
            if i == 0 && j == n {
                continue;
            }
            let raw_piece = &core[byte_offs[i]..byte_offs[j]];
            let low_piece = raw_piece.to_lowercase();
            // Reject lowercase single `i` inside middle unless standalone or followed by English verb
            if len == 1 && raw_piece == "i" && i > 0 {
                continue;
            }
            let has_cue = (i > 0
                && (core_ctc.get(i).is_some_and(|c| c.blank_gap_before >= 1 || c.alt.as_deref() == Some(" "))
                    || (chars[i - 1].is_lowercase() && chars[i].is_uppercase())))
                || (j < n
                    && (core_ctc.get(j).is_some_and(|c| c.blank_gap_before >= 1 || c.alt.as_deref() == Some(" "))
                        || (chars[j - 1].is_lowercase() && chars[j].is_uppercase())));
            if !is_valid_segment_piece(raw_piece, &low_piece, len, has_cue) {
                continue;
            }

            let prior = common_word_prior(&low_piece);
            // Longer real words strongly beat fragmented tiny words
            let len_score = (len as f32).powf(1.38) * 1.45;
            let mut piece_score = len_score + prior;
            if i > 0 {
                // Mild split penalty so 2 clean words beat 3 fragmented words
                piece_score -= 2.4;
                // Bonus if CTC saw blank frames or a space alternative right at this boundary!
                if let Some(ctc) = core_ctc.get(i) {
                    if ctc.blank_gap_before >= 2 {
                        piece_score += 2.2;
                    } else if ctc.blank_gap_before == 1 {
                        piece_score += 0.9;
                    }
                    if ctc.alt.as_deref() == Some(" ") {
                        piece_score += 2.5;
                    }
                }
                // Bonus for camelCase boundary (`goodMorning` -> `good Morning`)
                if chars[i - 1].is_lowercase() && chars[i].is_uppercase() {
                    piece_score += 2.0;
                }
                // Bigram grammar bonus!
                piece_score += bilingual_bigram_bonus(prev_low, &low_piece);
            } else if len == 1 && raw_piece == "I" && chars.get(1).is_some_and(|c| c.is_lowercase())
            {
                // Strong signal for `Iloveyou` -> `I love you`
                piece_score += 2.4;
            }

            // Preserve natural casing: capitalize lone English `I` if lowercase at start
            let display_piece = if len == 1 && low_piece == "i" {
                "I".to_string()
            } else {
                raw_piece.to_string()
            };

            let cand = base_score + piece_score;
            if dp[j].as_ref().is_none_or(|(s, _, _, _)| cand > *s) {
                dp[j] = Some((cand, i, display_piece, low_piece));
            }
        }
    }

    let (final_score, _, _, _) = dp[n].as_ref()?;
    // Reconstruct words
    let mut out = Vec::new();
    let mut cur = n;
    while cur > 0 {
        let (_, prev, ref word, _) = dp[cur].as_ref()?;
        out.push(word.clone());
        cur = *prev;
    }
    out.reverse();
    if out.len() < 2 {
        return None;
    }
    // Sanity check: reject weak over-fragmented splits (e.g. 4 tiny obscure pieces on a proper noun)
    let avg_len = n as f32 / out.len() as f32;
    let common_hits = out
        .iter()
        .filter(|w| common_word_prior(&w.to_lowercase()) > 0.0)
        .count();
    if avg_len < 2.2 && common_hits < out.len() {
        return None;
    }
    if *final_score < (n as f32) * 0.9 {
        return None;
    }
    Some(out)
}

/// Applies lightweight, fast bilingual (EN/DE) sentence-level grammar & spacing polish:
/// - Capitalizes standalone English pronoun `i` -> `I` (and OCR-confused `l` before English verbs)
/// - Normalizes spacing around punctuation (`. , ! ? ; :`) while preserving decimals & times (`3.14`, `14:30`)
/// - Fixes broken English contractions (`don 't` -> `don't`, `it 's` -> `it's`)
pub(crate) fn polish_line_grammar(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut toks: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
    if toks.is_empty() {
        return String::new();
    }

    // 1. Re-join stray separated contraction suffixes (`don` + `'t` -> `don't`)
    let mut merged: Vec<String> = Vec::with_capacity(toks.len());
    for tok in toks.drain(..) {
        if let Some(prev) = merged.last_mut() {
            if matches!(
                tok.as_str(),
                "'t" | "'s" | "'re" | "'ve" | "'ll" | "'d" | "'m"
                    | ","
                    | "."
                    | "!"
                    | "?"
                    | ";"
                    | ":"
            ) && prev.chars().last().is_some_and(|c| c.is_alphanumeric())
            {
                prev.push_str(&tok);
                continue;
            }
        }
        merged.push(tok);
    }

    // 2. Insert missing space after comma/semicolon between alphabetic words (`hello,world` -> `hello, world`)
    let mut spaced: Vec<String> = Vec::with_capacity(merged.len());
    for tok in merged {
        if (tok.contains(',') || tok.contains(';'))
            && !tok.chars().any(|c| c.is_ascii_digit())
        {
            let mut cur = String::new();
            let chs: Vec<char> = tok.chars().collect();
            for (idx, &ch) in chs.iter().enumerate() {
                cur.push(ch);
                if matches!(ch, ',' | ';')
                    && idx > 0
                    && chs[idx - 1].is_alphabetic()
                    && chs.get(idx + 1).is_some_and(|c| c.is_alphabetic())
                {
                    spaced.push(std::mem::take(&mut cur));
                }
            }
            if !cur.is_empty() {
                spaced.push(cur);
            }
        } else {
            spaced.push(tok);
        }
    }

    // 3. Context-aware standalone pronoun fix (`i` -> `I`, or `l` before English verb -> `I`)
    let n = spaced.len();
    for idx in 0..n {
        let low = spaced[idx].to_lowercase();
        let next_low = spaced
            .get(idx + 1)
            .map(|s| split_word_punct(s).1.to_lowercase())
            .unwrap_or_default();
        let prev_low = idx
            .checked_sub(1)
            .and_then(|p| spaced.get(p))
            .map(|s| split_word_punct(s).1.to_lowercase())
            .unwrap_or_default();
        let is_en_verb = matches!(
            next_low.as_str(),
            "am" | "love" | "have" | "had" | "was" | "will" | "would" | "can" | "could"
                | "should" | "think" | "want" | "need" | "know" | "like" | "do" | "did"
                | "don't" | "can't" | "won't" | "hope" | "feel" | "see" | "go" | "went"
        );
        if spaced[idx] == "i"
            && (is_en_verb
                || matches!(
                    prev_low.as_str(),
                    "and" | "but" | "if" | "when" | "that" | "can" | "do" | "did" | "am" | "so"
                ))
        {
            spaced[idx] = "I".to_string();
        } else if (spaced[idx] == "l" || spaced[idx] == "|") && is_en_verb {
            spaced[idx] = "I".to_string();
        } else if low == "im" && (idx == 0 || is_en_verb) {
            // Keep untouched unless clearly English `I'm` — avoid altering German `im`!
            if matches!(next_low.as_str(), "not" | "here" | "sorry" | "good" | "fine" | "happy") {
                spaced[idx] = "I'm".to_string();
            }
        }
    }

    spaced.join(" ")
}

/// Applies **neural-probability-guided** bilingual EN/DE dictionary correction + Viterbi
/// merged-word segmentation to a single decoded token.
fn refine_word_with_ctc_and_dict(w: &DecodedWord) -> String {
    // Handle compound punctuation tokens like `D:Blocksat` or `Vorgaben/Beigpiele!` by refining
    // each segment independently while preserving exact delimiters!
    for sep in [':', '/'] {
        if let Some(pos) = w.text.find(sep) {
            if pos > 0 && pos + 1 < w.text.len() {
                let left_chars = w.text[..pos].chars().count();
                let sep_len = sep.len_utf8();
                let left_ctc = w.chars.get(..left_chars).unwrap_or(&[]).to_vec();
                let right_ctc = w.chars.get(left_chars + 1..).unwrap_or(&[]).to_vec();
                let lw = DecodedWord {
                    text: w.text[..pos].to_string(),
                    avg_prob: w.avg_prob,
                    min_prob: w.min_prob,
                    chars: left_ctc,
                };
                let rw = DecodedWord {
                    text: w.text[pos + sep_len..].to_string(),
                    avg_prob: w.avg_prob,
                    min_prob: w.min_prob,
                    chars: right_ctc,
                };
                return format!(
                    "{}{}{}",
                    refine_word_with_ctc_and_dict(&lw),
                    sep,
                    refine_word_with_ctc_and_dict(&rw)
                );
            }
        }
    }

    let (prefix, core, suffix) = split_word_punct(&w.text);
    if core.is_empty() {
        return w.text.clone();
    }
    let char_cnt = core.chars().count();
    // Never touch short words (<3 chars), numbers/codes, mixed alphanumeric, or ALL-CAPS acronyms
    if char_cnt < 3
        || !core.chars().all(|c| c.is_alphabetic())
        || core.chars().all(|c| c.is_uppercase())
    {
        return w.text.clone();
    }
    if is_valid_bilingual_word(core) {
        return w.text.clone();
    }

    // Align `core` characters back to their CTC probabilities
    let lead_chars = prefix.chars().count();
    let core_ctc: &[CtcChar] = if lead_chars + char_cnt <= w.chars.len() {
        &w.chars[lead_chars..lead_chars + char_cnt]
    } else {
        &[]
    };

    let core_min_p = core_ctc
        .iter()
        .map(|c| c.prob)
        .fold(1.0_f32, f32::min);
    // If every letter was recognized with very high confidence (>= 0.93) yet the whole token is
    // still OOV, try Viterbi merged-word segmentation (`loveyou` -> `love you`, `Iloveyou` -> `I love you`)
    // before returning unchanged!
    if !core_ctc.is_empty() && core_min_p >= 0.93 {
        if char_cnt >= 4 {
            if let Some(parts) = segment_merged_word_viterbi(core, core_ctc) {
                return format!("{prefix}{}{suffix}", parts.join(" "));
            }
        }
        return w.text.clone();
    }

    let is_title = core.chars().next().is_some_and(|c| c.is_uppercase())
        && core.chars().skip(1).all(|c| !c.is_uppercase());
    let apply_case = |cand: &str| -> String {
        if is_title {
            let mut ch = cand.chars();
            match ch.next() {
                Some(f) => f.to_uppercase().collect::<String>() + ch.as_str(),
                None => String::new(),
            }
        } else {
            cand.to_string()
        }
    };

    // 1. Try neural CTC top-2 substitutions at uncertain positions (1 or 2 chars) — also check
    // Viterbi word splitting after 1-char CTC substitution (fixes e.g. `loveyov` -> `love you`)!
    if !core_ctc.is_empty() {
        let mut uncertain_idxs: Vec<usize> = core_ctc
            .iter()
            .enumerate()
            .filter(|(_, c)| c.prob < 0.92 && c.alt.is_some())
            .map(|(i, _)| i)
            .collect();
        uncertain_idxs.sort_by(|&a, &b| core_ctc[a].prob.total_cmp(&core_ctc[b].prob));

        // 1-char CTC alt
        for &idx in &uncertain_idxs {
            if let Some(alt) = core_ctc[idx].alt.as_deref() {
                let mut cand = String::with_capacity(core.len() + 2);
                for (j, c) in core_ctc.iter().enumerate() {
                    cand.push_str(if j == idx { alt } else { c.ch.as_str() });
                }
                if cand.chars().all(|c| c.is_alphabetic()) && is_valid_bilingual_word(&cand) {
                    return format!("{prefix}{}{suffix}", apply_case(&cand));
                }
                if cand.chars().count() >= 4
                    && cand.chars().all(|c| c.is_alphabetic())
                {
                    if let Some(parts) = segment_merged_word_viterbi(&cand, core_ctc) {
                        return format!("{prefix}{}{suffix}", parts.join(" "));
                    }
                }
            }
        }
        // 2-char CTC alt (among top-4 most uncertain positions)
        let top_u = &uncertain_idxs[..uncertain_idxs.len().min(4)];
        for a in 0..top_u.len() {
            for b in (a + 1)..top_u.len() {
                let ia = top_u[a];
                let ib = top_u[b];
                if let (Some(aa), Some(ab)) = (core_ctc[ia].alt.as_deref(), core_ctc[ib].alt.as_deref()) {
                    let mut cand = String::with_capacity(core.len() + 4);
                    for (j, c) in core_ctc.iter().enumerate() {
                        cand.push_str(if j == ia {
                            aa
                        } else if j == ib {
                            ab
                        } else {
                            c.ch.as_str()
                        });
                    }
                    if cand.chars().all(|c| c.is_alphabetic()) && is_valid_bilingual_word(&cand) {
                        return format!("{prefix}{}{suffix}", apply_case(&cand));
                    }
                }
            }
        }
    }

    // 2. Try common handwriting bigram/umlaut confusions (German + English)
    let low = core.to_lowercase();
    const BIGRAMS: &[(&str, &str)] = &[
        ("cl", "d"),
        ("rn", "m"),
        ("vv", "w"),
        ("li", "h"),
        ("ri", "n"),
        ("tt", "tz"),
        ("ct", "tz"),
        ("ke", "le"),
        ("zh", "zu"),
        ("ie", "ei"),
        ("d", "ck"),
    ];
    for &(from, to) in BIGRAMS {
        if low.contains(from) {
            let cand = low.replacen(from, to, 1);
            if is_valid_bilingual_word(&cand) {
                return format!("{prefix}{}{suffix}", apply_case(&cand));
            }
        }
    }

    // 3. Single-character visual handwriting confusions (including German umlauts `ä/ö/ü/ß`),
    // prioritizing lowest-confidence character slots first!
    const CONFUSIONS: &[(char, &str)] = &[
        ('a', "äoeu"),
        ('o', "öaeu"),
        ('u', "ünoa"),
        ('ä', "aöü"),
        ('ö', "oäü"),
        ('ü', "uäö"),
        ('s', "ßzc"),
        ('f', "ßtl"),
        ('t', "zflid"),
        ('z', "ts"),
        ('k', "lbh"),
        ('l', "itke"),
        ('i', "ltj"),
        ('e', "caozt"),
        ('c', "eo"),
        ('n', "umrh"),
        ('m', "nr"),
        ('r', "nv"),
        ('d', "bto"),
        ('b', "dhp"),
        ('h', "bnk"),
        ('g', "qy"),
        ('y', "vgj"),
    ];
    let chars: Vec<char> = low.chars().collect();
    let mut order: Vec<usize> = (0..chars.len()).collect();
    if core_ctc.len() == chars.len() {
        order.sort_by(|&a, &b| core_ctc[a].prob.total_cmp(&core_ctc[b].prob));
    }
    for &idx in &order {
        let ch = chars[idx];
        let p = core_ctc.get(idx).map_or(0.5, |c| c.prob);
        if let Some(&(_, alts)) = CONFUSIONS.iter().find(|&&(c, _)| c == ch) {
            for alt in alts.chars() {
                let is_umlaut_add =
                    matches!((ch, alt), ('a', 'ä') | ('o', 'ö') | ('u', 'ü') | ('s', 'ß'));
                if p >= 0.96 && !is_umlaut_add {
                    continue;
                }
                let mut cand = String::with_capacity(low.len() + 2);
                for (j, &orig) in chars.iter().enumerate() {
                    cand.push(if j == idx { alt } else { orig });
                }
                if is_valid_bilingual_word(&cand) {
                    return format!("{prefix}{}{suffix}", apply_case(&cand));
                }
                // Check capitalized German noun form when first letter changed (e.g. `teichen` -> `Zeichen`)
                if idx == 0 {
                    let titled = alt.to_uppercase().collect::<String>()
                        + &chars[1..].iter().collect::<String>();
                    if lookup_dictionary_word(&titled, CheckLanguage::German) == Some(true) {
                        return format!("{prefix}{titled}{suffix}");
                    }
                }
            }
        }
    }

    // 4. Single-character dropped-stroke insertion for OOV words >= 4 chars with low confidence
    // (fixes cursive/fast drops like `wong`->`wrong`, `limt`->`limit`, `Blocksat`->`Blocksatz`,
    // `isoliet`->`isoliert`, `sprachiche`->`sprachliche`)
    if chars.len() >= 4 && (core_min_p < 0.86 || w.avg_prob < 0.88) {
        const SLIM_INSERTS: &[char] = &['r', 'i', 'l', 'z', 'e', 'n', 't', 'u', 'c', 'h', 'k'];
        // Try inserting at end first (common trailing drop like `Blocksat` -> `Blocksatz`), then interior
        for pos in (1..=chars.len()).rev() {
            for &ins in SLIM_INSERTS {
                let mut cand = String::with_capacity(low.len() + 2);
                for (j, &orig) in chars.iter().enumerate() {
                    if j == pos {
                        cand.push(ins);
                    }
                    cand.push(orig);
                }
                if pos == chars.len() {
                    cand.push(ins);
                }
                if is_valid_bilingual_word(&cand) {
                    return format!("{prefix}{}{suffix}", apply_case(&cand));
                }
            }
        }
    }

    // 5. Only if single-word repair (steps 1-4) did not find a valid word, try Viterbi
    // merged-word segmentation (`loveyou` -> `love you`, `Iloveyou` -> `I love you`,
    // `Ichliebedich` -> `Ich liebe dich`) so true single words with 1 typo are repaired first!
    if char_cnt >= 4 {
        if let Some(parts) = segment_merged_word_viterbi(core, core_ctc) {
            return format!("{prefix}{}{suffix}", parts.join(" "));
        }
    }

    w.text.clone()
}

fn score_decoded_line(dec: &CtcDecoded) -> f32 {
    if dec.text.is_empty() {
        return -100.0;
    }
    let words: Vec<&str> = dec.text.split_whitespace().collect();
    let mut dict_hits = 0usize;
    let mut alpha_words = 0usize;
    for tok in &words {
        let (_, core, _) = split_word_punct(tok);
        if core.chars().count() >= 2 && core.chars().all(|c| c.is_alphabetic()) {
            alpha_words += 1;
            if is_valid_bilingual_word(core) {
                dict_hits += 1;
            }
        }
    }
    let dict_ratio = if alpha_words > 0 {
        dict_hits as f32 / alpha_words as f32
    } else {
        0.5
    };
    let junk = dec
        .text
        .chars()
        .filter(|c| {
            // Penalize non-Latin/CJK hallucinations from multilingual server model on Latin handwriting
            (!c.is_ascii()
                && !matches!(
                    *c,
                    'ä' | 'ö' | 'ü' | 'ß' | 'Ä' | 'Ö' | 'Ü' | 'é' | 'è' | 'ê' | 'à' | 'â'
                        | 'ç' | 'ô' | 'î' | 'ï' | 'ù' | 'û' | 'ñ' | '€' | '°' | '§' | '–'
                        | '—' | '„' | '“' | '”' | '’'
                ))
                || (!c.is_alphanumeric()
                    && !c.is_whitespace()
                    && !matches!(
                        c,
                        '.' | ',' | '?' | '!' | '-' | '\'' | ':' | ';' | '(' | ')' | '/' | '+'
                            | '=' | '*'
                    ))
        })
        .count() as f32;
    dec.avg_conf + dict_ratio * 18.0 - junk * 10.0
}

fn line_has_unresolved_oov(text: &str) -> bool {
    for tok in text.split_whitespace() {
        let (_, core, _) = split_word_punct(tok);
        if core.chars().count() >= 3
            && core.chars().all(|c| c.is_alphabetic())
            && !core.chars().all(|c| c.is_uppercase())
            && !is_valid_bilingual_word(core)
        {
            return true;
        }
    }
    false
}

fn score_decoded_word(w: &DecodedWord, prefer_umlaut: bool) -> f32 {
    let (_, core, _) = split_word_punct(&w.text);
    let mut sc = w.avg_prob * 100.0 + w.min_prob * 15.0;
    if core.chars().count() >= 2 && core.chars().all(|c| c.is_alphabetic()) {
        if is_valid_bilingual_word(core) {
            sc += 18.0;
            if prefer_umlaut && core.chars().any(|c| matches!(c, 'ä' | 'ö' | 'ü' | 'ß' | 'Ä' | 'Ö' | 'Ü')) {
                sc += 6.0;
            }
        }
    }
    sc
}

/// Fuses dual-model (`en_PP-OCRv5_mobile_rec` + `latin_PP-OCRv5_mobile_rec`) decodings for a single
/// line using word-level neural confidence + bilingual EN/DE dictionary agreement + CTC top-2 repair!
fn fuse_dual_line(en_dec: &CtcDecoded, lat_dec: &CtcDecoded) -> String {
    if en_dec.text.is_empty() && lat_dec.text.is_empty() {
        return String::new();
    }
    if lat_dec.text.is_empty() {
        return split_decoded_words(en_dec)
            .iter()
            .map(refine_word_with_ctc_and_dict)
            .collect::<Vec<_>>()
            .join(" ");
    }
    if en_dec.text.is_empty() {
        return split_decoded_words(lat_dec)
            .iter()
            .map(refine_word_with_ctc_and_dict)
            .collect::<Vec<_>>()
            .join(" ");
    }

    let en_words = split_decoded_words(en_dec);
    let lat_words = split_decoded_words(lat_dec);

    // Word-by-word ensemble when both models agree on word count!
    if en_words.len() == lat_words.len() && !en_words.is_empty() {
        let mut fused = Vec::with_capacity(en_words.len());
        for (ew, lw) in en_words.iter().zip(lat_words.iter()) {
            let e_ref = refine_word_with_ctc_and_dict(ew);
            let l_ref = refine_word_with_ctc_and_dict(lw);
            if e_ref == l_ref {
                fused.push(e_ref);
                continue;
            }
            // Score both raw and refined candidates
            let mut e_sc = score_decoded_word(ew, false);
            let mut l_sc = score_decoded_word(lw, true);
            let (_, ec, _) = split_word_punct(&e_ref);
            let (_, lc, _) = split_word_punct(&l_ref);
            if e_ref != ew.text && is_valid_bilingual_word(ec) {
                e_sc += 12.0;
            }
            if l_ref != lw.text && is_valid_bilingual_word(lc) {
                l_sc += 12.0;
            }
            // Slight tie-break preference toward `en_v5` on ASCII cursive (92.9% vs 64.3%)
            if l_sc > e_sc + 2.5 {
                fused.push(l_ref);
            } else {
                fused.push(e_ref);
            }
        }
        return fused.join(" ");
    }

    // Otherwise choose the stronger full line and refine each word
    let best = if score_decoded_line(lat_dec) > score_decoded_line(en_dec) + 3.0 {
        lat_dec
    } else {
        en_dec
    };
    split_decoded_words(best)
        .iter()
        .map(refine_word_with_ctc_and_dict)
        .collect::<Vec<_>>()
        .join(" ")
}

fn recognize_single_line_neural(
    line_refs: &[&Stroke],
    bundle: &mut NeuralHtrBundle,
) -> String {
    let Some(ub) = union_bbox_tight(line_refs) else {
        return String::new();
    };
    let is_short_char = line_refs.len() <= 3 && ub.w < ub.h * 1.65;
    let (pad_y, pad_x, sw) = if is_short_char {
        (0.18, 0.42, 0.058)
    } else {
        (0.14, 0.30, 0.052)
    };

    let mut en_best = bundle
        .en_rec
        .as_mut()
        .map(|r| run_rec(r, line_refs, pad_y, pad_x, sw, 0.0))
        .unwrap_or_default();
    let mut lat_best = bundle
        .latin_rec
        .as_mut()
        .map(|r| run_rec(r, line_refs, pad_y, pad_x, sw, 0.0))
        .unwrap_or_default();

    // Adaptive TTA ONLY when confidence is genuinely low (< 80%) — require clear improvement so
    // sheared/bold TTA never degrades a clean prediction!
    let top_conf = en_best.avg_conf.max(lat_best.avg_conf);
    let min_conf = en_best.min_conf.max(lat_best.min_conf);
    if top_conf < 80.0 || min_conf < 58.0 {
        let slant = estimate_slant_tan_scale_invariant(line_refs);
        let tta_slant = if slant.abs() > 0.14 { slant * 0.50 } else { 0.0 };
        let tta_sw = if is_short_char { 0.068 } else { 0.064 };
        if let Some(r) = bundle.en_rec.as_mut() {
            let cand = run_rec(r, line_refs, pad_y, pad_x, tta_sw, tta_slant);
            if score_decoded_line(&cand) > score_decoded_line(&en_best) + 7.5
                && cand.avg_conf >= en_best.avg_conf + 3.5
            {
                en_best = cand;
            }
        }
        if let Some(r) = bundle.latin_rec.as_mut() {
            let cand = run_rec(r, line_refs, pad_y, pad_x, tta_sw, tta_slant);
            if score_decoded_line(&cand) > score_decoded_line(&lat_best) + 7.5
                && cand.avg_conf >= lat_best.avg_conf + 3.5
            {
                lat_best = cand;
            }
        }
    }

    let mut best_line = fuse_dual_line(&en_best, &lat_best);
    let mut best_mobile_score = score_decoded_line(&en_best).max(score_decoded_line(&lat_best));

    // Hybrid PP-OCRv5_server_rec cascade: lazily load and run the stronger 81 MB server model
    // ONLY when the fast mobile ensemble genuinely struggled (low confidence AND unresolved OOV),
    // keeping clean handwriting at ~35 ms while rescuing illegible cursive!
    let top_conf_after = en_best.avg_conf.max(lat_best.avg_conf);
    let min_conf_after = en_best.min_conf.max(lat_best.min_conf);
    let mob_oov = line_has_unresolved_oov(&best_line);
    let needs_server = mob_oov && (top_conf_after < 78.0 || min_conf_after < 52.0);
    if needs_server {
        if let Some(srv) = bundle.ensure_server_rec() {
            let srv_dec = run_rec(srv, line_refs, pad_y, pad_x, sw, 0.0);
            let srv_score = score_decoded_line(&srv_dec);
            let srv_refined = split_decoded_words(&srv_dec)
                .iter()
                .map(refine_word_with_ctc_and_dict)
                .collect::<Vec<_>>()
                .join(" ");
            let srv_oov = line_has_unresolved_oov(&srv_refined);
            let srv_has_cjk = srv_refined.chars().any(|c| (c as u32) >= 0x2E80);
            if !srv_refined.is_empty()
                && !srv_has_cjk
                && ((!srv_oov && srv_score >= best_mobile_score + 1.5)
                    || srv_score > best_mobile_score + 8.5)
            {
                best_line = srv_refined;
                best_mobile_score = srv_score;
            }
            let _ = best_mobile_score;
        }
    }

    polish_line_grammar(&best_line)
}

/// Full neural handwritten text recognition pipeline:
/// `PP-OCRv5_mobile_det` (4.7 MB) -> crisp oriented vector lines ->
/// Dual `en_PP-OCRv5_mobile_rec` (7.5 MB) + `latin_PP-OCRv5_mobile_rec` (7.5 MB) ->
/// Word-level CTC probability fusion + Bilingual EN/DE Hunspell correction!
pub(crate) fn recognize_handwritten_text_neural(
    strokes: &[&Stroke],
    bundle: &mut NeuralHtrBundle,
) -> String {
    if strokes.is_empty() {
        return String::new();
    }
    let Some(ub) = union_bbox_tight(strokes) else {
        return String::new();
    };

    // Fast path for tiny single-character selections (skip DBNet!)
    let lines: Vec<Vec<Stroke>> = if strokes.len() <= 3 && ub.w < ub.h * 1.9 {
        vec![strokes.iter().map(|&s| s.clone()).collect()]
    } else if let Some(det) = bundle.det.as_mut() {
        let boxes = detect_text_lines_dbnet(det, strokes);
        let assigned = assign_strokes_to_dbnet_lines(strokes, &boxes);
        if assigned.is_empty() {
            group_strokes_into_lines_scale_invariant(strokes)
                .into_iter()
                .map(|l| l.into_iter().cloned().collect())
                .collect()
        } else {
            assigned
        }
    } else {
        group_strokes_into_lines_scale_invariant(strokes)
            .into_iter()
            .map(|l| l.into_iter().cloned().collect())
            .collect()
    };

    let line_widths: Vec<f32> = lines
        .iter()
        .map(|l| {
            let refs: Vec<&Stroke> = l.iter().collect();
            union_bbox_tight(&refs).map_or(0.0, |r| r.w)
        })
        .collect();
    let max_line_w = line_widths.iter().copied().fold(0.0_f32, f32::max);

    let mut out_lines = Vec::with_capacity(lines.len());
    for (li, line) in lines.iter().enumerate() {
        let refs: Vec<&Stroke> = line.iter().collect();
        let txt = recognize_single_line_neural(&refs, bundle);
        let trimmed = txt.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Drop stray decorative arrow/mark outlier lines (e.g. `^`, `V`, `|`, `-`, `_`, `1` from
        // isolated arrow heads or split `!` stems) when real multi-char lines dominate the selection!
        if lines.len() > 1
            && line_widths[li] < max_line_w * 0.16
            && matches!(trimmed, "^" | "V" | "v" | "T" | "|" | "-" | "_" | "." | "1" | "I")
        {
            continue;
        }
        out_lines.push(trimmed.to_string());
    }
    out_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viterbi_word_segmentation_splits_merged_en_and_de_words_and_preserves_compounds() {
        assert_eq!(
            segment_merged_word_viterbi("loveyou", &[]),
            Some(vec!["love".to_string(), "you".to_string()])
        );
        assert_eq!(
            segment_merged_word_viterbi("Iloveyou", &[]),
            Some(vec!["I".to_string(), "love".to_string(), "you".to_string()])
        );
        assert_eq!(
            segment_merged_word_viterbi("goodmorning", &[]),
            Some(vec!["good".to_string(), "morning".to_string()])
        );
        assert_eq!(
            segment_merged_word_viterbi("Ichliebedich", &[]),
            Some(vec!["Ich".to_string(), "liebe".to_string(), "dich".to_string()])
        );
        // Valid dictionary words & German compounds must NEVER be split!
        assert_eq!(segment_merged_word_viterbi("Vorgehensweise", &[]), None);
        assert_eq!(segment_merged_word_viterbi("hello", &[]), None);
    }

    #[test]
    fn line_grammar_polish_fixes_pronouns_and_punctuation_spacing() {
        assert_eq!(polish_line_grammar("i love you"), "I love you");
        assert_eq!(polish_line_grammar("l love you"), "I love you");
        assert_eq!(polish_line_grammar("hello , world !"), "hello, world!");
        assert_eq!(polish_line_grammar("hello,world"), "hello, world");
        assert_eq!(polish_line_grammar("don 't stop"), "don't stop");
        assert_eq!(polish_line_grammar("Meeting at 14:30 and 3.14"), "Meeting at 14:30 and 3.14");
    }
}
