use crate::model::geometry::{Point, Rect};
use crate::model::shape::{Shape, ShapeKind};
use crate::model::stroke::{Stroke, StrokePoint};

/// Result of holding `Ctrl` while drawing a freehand Pen stroke.
#[derive(Debug, Clone)]
pub enum RecognizedDrawing {
    /// Recognized a crisp geometric primitive (Line, Triangle/Polygon, Rectangle/Square, Circle/Ellipse).
    Shape { shape: Shape, name: &'static str },
    /// Did not match a rigid primitive, so returned a clean smoothed version of the stroke.
    SmoothedStroke(Stroke),
}

#[inline]
fn dist_sq(a: Point, b: Point) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    dx * dx + dy * dy
}

#[inline]
fn sp_dist_sq(a: StrokePoint, b: StrokePoint) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    dx * dx + dy * dy
}

/// Recognizes geometric shapes drawn while holding `Ctrl` in Pen mode, with robust filtering
/// for corner hover wobbles, pen-lift hooks, and short "bug-spot" micro-edges:
/// - Straight lines (with near-0°/45°/90° snapping)
/// - Triangles (collapsing corner-hover micro-edges & snapping vertices to edge intersections)
/// - Rectangles & squares (axis-aligned snapping + near-square snap)
/// - Circles & ellipses (radial fit + near-circle snap)
/// - Closed polygons (5–6 vertices)
/// - Fallback: Chaikin-smoothed clean stroke
pub fn recognize_or_smooth(stroke: &Stroke, shape_id: String) -> RecognizedDrawing {
    let pts = &stroke.points;
    if pts.len() < 2 {
        return RecognizedDrawing::SmoothedStroke(stroke.clone());
    }

    // Single zero-alloc pass to compute path length and bounding box directly from `StrokePoint`s.
    let mut min_x = pts[0].x;
    let mut max_x = pts[0].x;
    let mut min_y = pts[0].y;
    let mut max_y = pts[0].y;
    let mut path_len = 0.0_f32;
    let mut prev = pts[0];
    for &p in &pts[1..] {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
        let dx = p.x - prev.x;
        let dy = p.y - prev.y;
        path_len += (dx * dx + dy * dy).sqrt();
        prev = p;
    }
    if path_len < 10.0 {
        return RecognizedDrawing::SmoothedStroke(stroke.clone());
    }

    let bbox = Rect::from_ltrb(min_x, min_y, max_x, max_y);
    let diag = (bbox.w * bbox.w + bbox.h * bbox.h).sqrt().max(1.0);
    let first = pts[0].pos();
    let last = pts[pts.len() - 1].pos();
    let end_gap = first.dist(last);

    // 1. Straight Line check (zero-alloc slice trim of small pen-down / pen-up hook jitter)
    let (trimmed_line, trim_n) = trim_endpoint_hooks_sp(pts, diag);
    let l_first = trimmed_line[0].pos();
    let l_last = trimmed_line[trimmed_line.len() - 1].pos();
    let l_gap = l_first.dist(l_last);
    if l_gap >= diag * 0.68 {
        let l_len = if trim_n == 0 {
            path_len
        } else {
            (path_len
                - polyline_length_sp(&pts[..=trim_n])
                - polyline_length_sp(&pts[pts.len() - 1 - trim_n..]))
            .max(0.0)
        };
        if l_len <= l_gap * 1.22 {
            let max_dev_sq = trimmed_line
                .iter()
                .map(|p| point_to_segment_dist_sq(p.pos(), l_first, l_last))
                .fold(0.0_f32, f32::max);
            let tol = (l_gap * 0.095).max(5.5);
            if max_dev_sq <= tol * tol {
                let (a, b) = snap_line_angle(l_first, l_last, 8.0);
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Line {
                            x1: a.x,
                            y1: a.y,
                            x2: b.x,
                            y2: b.y,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        proposed: false,
                        rationale: None,
                    },
                    name: "Line",
                };
            }
        }
    }

    // 2. Closed shape checks (zero-alloc overshoot trim directly on `&[StrokePoint]`)
    let cleaned_sp = trim_closed_loop_overshoot_sp(pts, diag);
    let loop_first = cleaned_sp[0].pos();
    let loop_last = cleaned_sp[cleaned_sp.len() - 1].pos();
    let loop_gap = loop_first.dist(loop_last);
    let loop_bbox = if cleaned_sp.len() == pts.len() {
        bbox
    } else {
        points_bbox_sp(cleaned_sp)
    };
    let loop_diag = (loop_bbox.w * loop_bbox.w + loop_bbox.h * loop_bbox.h)
        .sqrt()
        .max(1.0);

    let is_closed =
        (end_gap <= (diag * 0.38).max(24.0) || loop_gap <= (loop_diag * 0.34).max(24.0))
            && loop_bbox.w >= 12.0
            && loop_bbox.h >= 12.0;

    if is_closed {
        let cleaned_loop: Vec<Point> = cleaned_sp.iter().map(|p| p.pos()).collect();

        // Compute simplified polygon with multi-stage corner jitter & micro-edge cleanup
        let simp = extract_clean_polygon(&cleaned_loop, loop_diag);

        // Compute Circle / Ellipse radial fit error for comparison against polygons
        let cx = loop_bbox.x + loop_bbox.w * 0.5;
        let cy = loop_bbox.y + loop_bbox.h * 0.5;
        let inv_rx = 1.0 / (loop_bbox.w * 0.5).max(1.0);
        let inv_ry = 1.0 / (loop_bbox.h * 0.5).max(1.0);
        let mean_radial_err = cleaned_loop
            .iter()
            .map(|&p| {
                let nx = (p.x - cx) * inv_rx;
                let ny = (p.y - cy) * inv_ry;
                ((nx * nx + ny * ny).sqrt() - 1.0).abs()
            })
            .sum::<f32>()
            / cleaned_loop.len().max(1) as f32;

        let mut dist_scratch: Vec<f32> = Vec::new();

        // 2a. Triangle (3 clean corners, including 4-corner wobbly triangles collapsed to 3!)
        if simp.len() == 3 {
            let tri_err = percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92, &mut dist_scratch);
            if tri_err <= (loop_diag * 0.11).max(7.5) {
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Polygon {
                            points: simp,
                            closed: true,
                            fill: None,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        proposed: false,
                        rationale: None,
                    },
                    name: "Triangle",
                };
            }
        }

        // 2b. Check if a 4-vertex polygon is actually a Triangle with a corner-hover "bug spot"
        // (i.e. removing 1 short/shallow vertex yields a clean 3-vertex triangle with low error!)
        if simp.len() == 4 {
            if let Some(tri) =
                try_collapse_quad_to_triangle(&cleaned_loop, &simp, loop_diag, &mut dist_scratch)
            {
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Polygon {
                            points: tri,
                            closed: true,
                            fill: None,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        proposed: false,
                        rationale: None,
                    },
                    name: "Triangle",
                };
            }

            // Otherwise check Rectangle / Square
            let quad_err =
                percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92, &mut dist_scratch);
            let right_angles = count_near_right_angles(&simp, 28.0);
            if quad_err <= (loop_diag * 0.11).max(7.5)
                && right_angles >= 3
                && mean_radial_err > 0.11
            {
                let mut rect = loop_bbox;
                let ratio = rect.w / rect.h.max(1.0);
                let label = if (0.85..=1.18).contains(&ratio) {
                    let side = (rect.w + rect.h) * 0.5;
                    let c = rect.center();
                    rect = Rect::new(c.x - side * 0.5, c.y - side * 0.5, side, side);
                    "Square"
                } else {
                    "Rectangle"
                };
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Rectangle {
                            rect,
                            label: None,
                            fill: None,
                            rounded: false,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        proposed: false,
                        rationale: None,
                    },
                    name: label,
                };
            }
        }

        // 2c. Circle / Ellipse fit
        if mean_radial_err <= 0.165 {
            let ratio = loop_bbox.w / loop_bbox.h.max(1.0);
            let (rect, name) = if (0.82..=1.22).contains(&ratio) {
                let d = (loop_bbox.w + loop_bbox.h) * 0.5;
                (Rect::new(cx - d * 0.5, cy - d * 0.5, d, d), "Circle")
            } else {
                (loop_bbox, "Ellipse")
            };
            return RecognizedDrawing::Shape {
                shape: Shape {
                    id: shape_id,
                    page_index: stroke.page_index,
                    kind: ShapeKind::Ellipse {
                        rect,
                        label: None,
                        fill: None,
                    },
                    stroke_color: stroke.color,
                    stroke_width: stroke.base_width,
                    proposed: false,
                    rationale: None,
                },
                name,
            };
        }

        // 2d. General clean closed polygon (4..=6 sides, e.g. diamond/pentagon/hexagon)
        if (4..=6).contains(&simp.len()) {
            let poly_err =
                percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92, &mut dist_scratch);
            if poly_err <= (loop_diag * 0.105).max(7.0) {
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Polygon {
                            points: simp,
                            closed: true,
                            fill: None,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        proposed: false,
                        rationale: None,
                    },
                    name: "Polygon",
                };
            }
        }
    }

    // 3. Fallback: Chaikin corner-cutting smooth stroke
    RecognizedDrawing::SmoothedStroke(smooth_stroke(stroke))
}

/// Trims tiny pen-down / pen-up hook jitter (up to 6% of point count) without allocating.
/// Returns `(slice, trim_n)` where `trim_n` is the number of points trimmed from each end.
#[inline]
fn trim_endpoint_hooks_sp(pts: &[StrokePoint], diag: f32) -> (&[StrokePoint], usize) {
    if pts.len() < 12 {
        return (pts, 0);
    }
    let trim_n = (pts.len() / 20).clamp(1, 3);
    let sub = &pts[trim_n..pts.len() - trim_n];
    let min_gap = diag * 0.55;
    if sub.len() >= 4 && sp_dist_sq(sub[0], sub[sub.len() - 1]) >= min_gap * min_gap {
        (sub, trim_n)
    } else {
        (pts, 0)
    }
}

/// If the tail of a closed stroke overshot past the start point, trims the overshoot tail cleanly
/// without allocating.
#[inline]
fn trim_closed_loop_overshoot_sp(pts: &[StrokePoint], diag: f32) -> &[StrokePoint] {
    if pts.len() < 12 {
        return pts;
    }
    let start = pts[0];
    let n = pts.len();
    let search_from = (n * 65) / 100;
    let mut best_idx = n - 1;
    let mut best_dist_sq = sp_dist_sq(pts[n - 1], start);
    for (i, &p) in pts.iter().enumerate().skip(search_from) {
        let d2 = sp_dist_sq(p, start);
        if d2 < best_dist_sq {
            best_dist_sq = d2;
            best_idx = i;
        }
    }
    let max_d = (diag * 0.18).max(16.0);
    if best_dist_sq <= max_d * max_d && best_idx >= search_from && best_idx < n - 1 {
        &pts[..=best_idx]
    } else {
        pts
    }
}

/// Extracts a clean simplified closed polygon by running iterative RDP, collapsing short "bug-spot"
/// micro-edges (corner hover fluctuations), and merging nearly-colinear vertices in-place.
fn extract_clean_polygon(pts: &[Point], diag: f32) -> Vec<Point> {
    let eps = (diag * 0.068).clamp(5.0, 22.0);
    let mut simp = rdp_simplify_closed(pts, eps);
    if simp.len() >= 2 && dist_sq(simp[0], *simp.last().unwrap()) <= (eps * 1.5) * (eps * 1.5) {
        simp.pop();
    }

    // Iteratively remove micro-edges (corner wobble/hover bugs) and shallow elbows in-place
    let perim = closed_perimeter(&simp).max(1.0);
    let min_edge = (perim * 0.095).max(14.0);
    collapse_short_edges_in_place(&mut simp, min_edge);
    merge_colinear_cycle_in_place(&mut simp, 28.0);
    collapse_short_edges_in_place(&mut simp, min_edge);
    merge_colinear_cycle_in_place(&mut simp, 26.0);
    simp
}

/// Collapses any edge shorter than `min_edge` in-place by replacing its two endpoints with the
/// exact intersection of the two neighboring long edges (or their midpoint if nearly parallel).
fn collapse_short_edges_in_place(cur: &mut Vec<Point>, min_edge: f32) {
    let min_edge_sq = min_edge * min_edge;
    let max_snap_sq = (min_edge * 1.6) * (min_edge * 1.6);
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        let mut shortest_i = 0;
        let mut shortest_len_sq = f32::MAX;
        for i in 0..n {
            let len_sq = dist_sq(cur[i], cur[(i + 1) % n]);
            if len_sq < shortest_len_sq {
                shortest_len_sq = len_sq;
                shortest_i = i;
            }
        }
        if shortest_len_sq < min_edge_sq {
            let i_prev = (shortest_i + n - 1) % n;
            let i_a = shortest_i;
            let i_b = (shortest_i + 1) % n;
            let i_next = (shortest_i + 2) % n;

            let mid = Point::new((cur[i_a].x + cur[i_b].x) * 0.5, (cur[i_a].y + cur[i_b].y) * 0.5);
            let snapped = line_intersection(cur[i_prev], cur[i_a], cur[i_b], cur[i_next])
                .filter(|&p| dist_sq(p, mid) <= max_snap_sq)
                .unwrap_or(mid);

            cur[i_a] = snapped;
            cur.remove(i_b);
            changed = true;
        }
    }
}

/// Checks whether a 4-vertex polygon is actually a triangle with one corner-wobble/bug-spot
/// edge (e.g., shortest edge < 24% of perimeter OR one angle near 180°, AND collapsing to 3
/// vertices fits the stroke cleanly!).
fn try_collapse_quad_to_triangle(
    raw: &[Point],
    quad: &[Point],
    diag: f32,
    dist_scratch: &mut Vec<f32>,
) -> Option<Vec<Point>> {
    if quad.len() != 4 {
        return None;
    }
    let perim = closed_perimeter(quad).max(1.0);
    let right_angles = count_near_right_angles(quad, 24.0);
    let max_snap_sq = (diag * 0.28) * (diag * 0.28);
    let max_err = (diag * 0.095).max(7.0);
    let mut best_tri: Option<(f32, [Point; 3])> = None;

    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) % 4];
        let edge_len = a.dist(b);
        if right_angles >= 3 && edge_len >= perim * 0.14 {
            continue;
        }
        if edge_len > perim * 0.24 {
            continue;
        }
        let prev = quad[(i + 3) % 4];
        let next = quad[(i + 2) % 4];
        let mid = Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        let corner = line_intersection(prev, a, b, next)
            .filter(|&p| dist_sq(p, mid) <= max_snap_sq)
            .unwrap_or(mid);

        let mut cand = [Point::new(0.0, 0.0); 3];
        let mut ci = 0;
        for k in 0..4 {
            if k == i {
                cand[ci] = corner;
                ci += 1;
            } else if k != (i + 1) % 4 {
                cand[ci] = quad[k];
                ci += 1;
            }
        }
        let err = percentile_dist_to_polygon(raw, &cand, 0.90, dist_scratch);
        if err <= max_err && best_tri.as_ref().is_none_or(|(be, _)| err < *be) {
            best_tri = Some((err, cand));
        }
    }

    best_tri.map(|(_, tri)| tri.to_vec())
}

fn line_intersection(p1: Point, p2: Point, p3: Point, p4: Point) -> Option<Point> {
    let denom = (p1.x - p2.x) * (p3.y - p4.y) - (p1.y - p2.y) * (p3.x - p4.x);
    if denom.abs() < 1e-4 {
        return None;
    }
    let a = p1.x * p2.y - p1.y * p2.x;
    let b = p3.x * p4.y - p3.y * p4.x;
    let x = (a * (p3.x - p4.x) - (p1.x - p2.x) * b) / denom;
    let y = (a * (p3.y - p4.y) - (p1.y - p2.y) * b) / denom;
    if x.is_finite() && y.is_finite() {
        Some(Point::new(x, y))
    } else {
        None
    }
}

fn closed_perimeter(poly: &[Point]) -> f32 {
    if poly.len() < 2 {
        return 0.0;
    }
    let mut sum = 0.0_f32;
    for i in 0..poly.len() {
        sum += poly[i].dist(poly[(i + 1) % poly.len()]);
    }
    sum
}

/// Applies light thinning + 2 passes of Chaikin corner-cutting smoothing while preserving pressure & tilt.
pub fn smooth_stroke(stroke: &Stroke) -> Stroke {
    if stroke.points.len() < 4 {
        return stroke.clone();
    }
    const MIN_THIN_DIST_SQ: f32 = 2.2 * 2.2;
    const STACK_CAP: usize = 64;

    let mut stack_buf = [stroke.points[0]; STACK_CAP];
    let mut stack_len = 1usize;
    let mut heap_buf: Option<Vec<StrokePoint>> = None;
    let mut last_kept = stroke.points[0];

    for &p in &stroke.points[1..stroke.points.len() - 1] {
        if sp_dist_sq(last_kept, p) >= MIN_THIN_DIST_SQ {
            last_kept = p;
            if let Some(ref mut v) = heap_buf {
                v.push(p);
            } else if stack_len < STACK_CAP {
                stack_buf[stack_len] = p;
                stack_len += 1;
            } else {
                let mut v = Vec::with_capacity(STACK_CAP * 2);
                v.extend_from_slice(&stack_buf[..stack_len]);
                v.push(p);
                heap_buf = Some(v);
            }
        }
    }
    let end_pt = *stroke.points.last().unwrap();
    if let Some(ref mut v) = heap_buf {
        v.push(end_pt);
    } else if stack_len < STACK_CAP {
        stack_buf[stack_len] = end_pt;
        stack_len += 1;
    } else {
        let mut v = Vec::with_capacity(STACK_CAP + 1);
        v.extend_from_slice(&stack_buf[..stack_len]);
        v.push(end_pt);
        heap_buf = Some(v);
    }

    let thinned_slice: &[StrokePoint] = match &heap_buf {
        Some(v) => v.as_slice(),
        None => &stack_buf[..stack_len],
    };

    // Stream 2 Chaikin corner-cutting passes directly into a single final buffer (zero intermediate Vec).
    let pts = if thinned_slice.len() < 3 {
        match heap_buf {
            Some(v) => v,
            None => thinned_slice.to_vec(),
        }
    } else {
        let mut out = Vec::with_capacity(thinned_slice.len() * 4);
        let mut q_prev = thinned_slice[0];
        out.push(q_prev);
        let mut push_q = |q_cur: StrokePoint| {
            out.push(q_prev.lerp(q_cur, 0.25));
            out.push(q_prev.lerp(q_cur, 0.75));
            q_prev = q_cur;
        };
        for win in thinned_slice.windows(2) {
            push_q(win[0].lerp(win[1], 0.25));
            push_q(win[0].lerp(win[1], 0.75));
        }
        let q_last = *thinned_slice.last().unwrap();
        push_q(q_last);
        out.push(q_last);
        out
    };

    Stroke {
        id: stroke.id,
        page_index: stroke.page_index,
        tool: stroke.tool,
        color: stroke.color,
        base_width: stroke.base_width,
        points: pts,
    }
}

fn snap_line_angle(a: Point, b: Point, deg_tol: f32) -> (Point, Point) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len = (dx * dx + dy * dy).sqrt();
    let angle_deg = dy.atan2(dx).to_degrees();
    for step in (-180..=180).step_by(45) {
        if (angle_deg - step as f32).abs() <= deg_tol {
            let rad = (step as f32).to_radians();
            return (a, Point::new(a.x + len * rad.cos(), a.y + len * rad.sin()));
        }
    }
    (a, b)
}

#[inline]
fn polyline_length_sp(pts: &[StrokePoint]) -> f32 {
    pts.windows(2)
        .map(|w| {
            let dx = w[1].x - w[0].x;
            let dy = w[1].y - w[0].y;
            (dx * dx + dy * dy).sqrt()
        })
        .sum()
}

#[inline]
fn points_bbox_sp(pts: &[StrokePoint]) -> Rect {
    let mut min_x = pts[0].x;
    let mut max_x = pts[0].x;
    let mut min_y = pts[0].y;
    let mut max_y = pts[0].y;
    for p in &pts[1..] {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Rect::from_ltrb(min_x, min_y, max_x, max_y)
}

#[inline]
fn point_to_segment_dist_sq(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let l2 = dx * dx + dy * dy;
    if l2 < 1e-6 {
        return dist_sq(p, a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0);
    let px = p.x - (a.x + t * dx);
    let py = p.y - (a.y + t * dy);
    px * px + py * py
}

/// Iterative stack-based Ramer-Douglas-Peucker simplification over a virtually closed loop,
/// using squared perpendicular distances and zero recursive `Vec` allocations.
fn rdp_simplify_closed(pts: &[Point], eps: f32) -> Vec<Point> {
    if pts.is_empty() {
        return Vec::new();
    }
    let append_close = pts.len() >= 2 && dist_sq(pts[0], *pts.last().unwrap()) > 1.0;
    let total_len = pts.len() + usize::from(append_close);
    if total_len <= 2 {
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(pts);
        if append_close {
            out.push(pts[0]);
        }
        return out;
    }
    let pt_at = |i: usize| -> Point {
        if i < pts.len() {
            pts[i]
        } else {
            pts[0]
        }
    };

    let eps_sq = eps * eps;
    let mut keep = vec![false; total_len];
    keep[0] = true;
    keep[total_len - 1] = true;

    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(32);
    stack.push((0, total_len - 1));

    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let first = pt_at(start);
        let last = pt_at(end);
        let mut max_d_sq = 0.0_f32;
        let mut idx = start;
        for i in (start + 1)..end {
            let d_sq = point_to_segment_dist_sq(pt_at(i), first, last);
            if d_sq > max_d_sq {
                max_d_sq = d_sq;
                idx = i;
            }
        }
        if max_d_sq > eps_sq {
            keep[idx] = true;
            stack.push((idx, end));
            stack.push((start, idx));
        }
    }

    let mut out = Vec::with_capacity(16);
    for (i, &k) in keep.iter().enumerate() {
        if k {
            out.push(pt_at(i));
        }
    }
    out
}

fn merge_colinear_cycle_in_place(cur: &mut Vec<Point>, colinear_deg_tol: f32) {
    if cur.len() <= 3 {
        return;
    }
    let min_cos = colinear_deg_tol.to_radians().cos();
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        for i in 0..n {
            let prev = cur[(i + n - 1) % n];
            let mid = cur[i];
            let next = cur[(i + 1) % n];
            let v1x = mid.x - prev.x;
            let v1y = mid.y - prev.y;
            let v2x = next.x - mid.x;
            let v2y = next.y - mid.y;
            let l1_sq = v1x * v1x + v1y * v1y;
            let l2_sq = v2x * v2x + v2y * v2y;
            if l1_sq < 16.0 || l2_sq < 16.0 {
                cur.remove(i);
                changed = true;
                break;
            }
            let cos_a = (v1x * v2x + v1y * v2y) / (l1_sq * l2_sq).sqrt();
            if cos_a >= min_cos {
                cur.remove(i);
                changed = true;
                break;
            }
        }
    }
}

/// Computes the `q`-th percentile distance from stroke points to the polygon outline
/// using squared distances, O(N) `select_nth_unstable_by`, and a single final `sqrt()`.
fn percentile_dist_to_polygon(
    pts: &[Point],
    poly: &[Point],
    q: f32,
    dists_sq: &mut Vec<f32>,
) -> f32 {
    let n = poly.len();
    if n < 2 || pts.is_empty() {
        return f32::MAX;
    }
    dists_sq.clear();
    dists_sq.reserve(pts.len().saturating_sub(dists_sq.capacity()));
    for &p in pts {
        let mut best_sq = f32::MAX;
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            best_sq = best_sq.min(point_to_segment_dist_sq(p, a, b));
        }
        dists_sq.push(best_sq);
    }
    let idx = ((dists_sq.len() - 1) as f32 * q.clamp(0.5, 1.0)).round() as usize;
    let (_, nth, _) = dists_sq.select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
    nth.sqrt()
}

fn count_near_right_angles(poly: &[Point], deg_tol: f32) -> usize {
    let n = poly.len();
    let max_abs_cos = (90.0 - deg_tol).to_radians().cos();
    let mut count = 0;
    for i in 0..n {
        let prev = poly[(i + n - 1) % n];
        let mid = poly[i];
        let next = poly[(i + 1) % n];
        let v1x = prev.x - mid.x;
        let v1y = prev.y - mid.y;
        let v2x = next.x - mid.x;
        let v2y = next.y - mid.y;
        let denom = ((v1x * v1x + v1y * v1y).max(1e-8) * (v2x * v2x + v2y * v2y).max(1e-8)).sqrt();
        let cos_a = ((v1x * v2x + v1y * v2y) / denom).clamp(-1.0, 1.0);
        if cos_a.abs() <= max_abs_cos {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::stroke::{StrokePoint, StrokeTool};

    fn make_stroke(pts: Vec<Point>) -> Stroke {
        Stroke {
            id: 1,
            page_index: 0,
            tool: StrokeTool::Pen,
            color: [0, 0, 0, 255],
            base_width: 2.0,
            points: pts
                .into_iter()
                .map(|p| StrokePoint::new(p.x, p.y, 0.7, 0.0, 0.0))
                .collect(),
        }
    }

    #[test]
    fn recognizes_line_triangle_rectangle_and_circle() {
        let line_pts: Vec<Point> = (0..=20)
            .map(|i| Point::new(50.0 + i as f32 * 10.0, 100.0 + (i as f32 * 0.2)))
            .collect();
        match recognize_or_smooth(&make_stroke(line_pts), "s1".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Line");
                if let ShapeKind::Line { y1, y2, .. } = shape.kind {
                    assert!((y1 - y2).abs() < 1.0);
                } else {
                    panic!("expected Line");
                }
            }
            _ => panic!("expected Line"),
        }

        // Triangle with a nasty corner-hover "bug spot" creating a 4th micro-edge + overshoot!
        let mut jitter_tri = Vec::new();
        let v = [
            Point::new(200.0, 100.0),
            Point::new(100.0, 250.0),
            Point::new(118.0, 258.0), // <-- corner-hover bug spot!
            Point::new(300.0, 250.0),
        ];
        for e in 0..v.len() {
            let a = v[e];
            let b = v[(e + 1) % v.len()];
            for k in 0..12 {
                let t = k as f32 / 12.0;
                jitter_tri.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
            }
        }
        // Overshoot slightly past top corner on pen lift
        jitter_tri.push(Point::new(200.0, 100.0));
        jitter_tri.push(Point::new(192.0, 112.0));
        match recognize_or_smooth(&make_stroke(jitter_tri), "s2".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Triangle", "wobbly 4-corner bug-spot triangle must snap cleanly to Triangle!");
                assert!(matches!(
                    shape.kind,
                    ShapeKind::Polygon {
                        ref points,
                        closed: true,
                        ..
                    } if points.len() == 3
                ));
            }
            other => panic!("expected Triangle, got {:?}", other),
        }

        let circ_pts: Vec<Point> = (0..=40)
            .map(|i| {
                let th = (i as f32 / 40.0) * std::f32::consts::TAU;
                Point::new(200.0 + 60.0 * th.cos(), 200.0 + 58.0 * th.sin())
            })
            .collect();
        match recognize_or_smooth(&make_stroke(circ_pts), "s3".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Circle");
                assert!(matches!(shape.kind, ShapeKind::Ellipse { .. }));
            }
            _ => panic!("expected Circle"),
        }

        let mut rect_pts = Vec::new();
        let rv = [
            Point::new(100.0, 100.0),
            Point::new(280.0, 102.0),
            Point::new(278.0, 190.0),
            Point::new(101.0, 189.0),
        ];
        for e in 0..4 {
            let a = rv[e];
            let b = rv[(e + 1) % 4];
            for k in 0..12 {
                let t = k as f32 / 12.0;
                rect_pts.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
            }
        }
        rect_pts.push(rv[0]);
        match recognize_or_smooth(&make_stroke(rect_pts), "s4".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Rectangle");
                assert!(matches!(shape.kind, ShapeKind::Rectangle { .. }));
            }
            _ => panic!("expected Rectangle"),
        }
    }
}
