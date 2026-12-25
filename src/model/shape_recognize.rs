use crate::model::geometry::{Point, Rect};
use crate::model::shape::{Shape, ShapeKind};
use crate::model::stroke::Stroke;

/// Result of holding `Ctrl` while drawing a freehand Pen stroke.
#[derive(Debug, Clone)]
pub enum RecognizedDrawing {
    /// Recognized a crisp geometric primitive (Line, Triangle/Polygon, Rectangle/Square, Circle/Ellipse).
    Shape { shape: Shape, name: &'static str },
    /// Did not match a rigid primitive, so returned a clean smoothed version of the stroke.
    SmoothedStroke(Stroke),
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
    let raw_pts: Vec<Point> = stroke.points.iter().map(|p| p.pos()).collect();
    if raw_pts.len() < 2 {
        return RecognizedDrawing::SmoothedStroke(stroke.clone());
    }

    let path_len = polyline_length(&raw_pts);
    if path_len < 10.0 {
        return RecognizedDrawing::SmoothedStroke(stroke.clone());
    }

    let bbox = points_bbox(&raw_pts);
    let diag = (bbox.w * bbox.w + bbox.h * bbox.h).sqrt().max(1.0);
    let first = raw_pts[0];
    let last = *raw_pts.last().unwrap();
    let end_gap = first.dist(last);

    // 1. Straight Line check (trim small pen-down / pen-up hook jitter at endpoints)
    let trimmed_line = trim_endpoint_hooks(&raw_pts, diag);
    let l_first = trimmed_line[0];
    let l_last = *trimmed_line.last().unwrap();
    let l_gap = l_first.dist(l_last);
    let l_len = polyline_length(&trimmed_line);
    if l_gap >= diag * 0.68 && l_len <= l_gap * 1.22 {
        let max_dev = trimmed_line
            .iter()
            .map(|&p| point_to_segment_dist(p, l_first, l_last))
            .fold(0.0_f32, f32::max);
        if max_dev <= (l_gap * 0.095).max(5.5) {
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

    // 2. Closed shape checks (robust against overshoot past start point & corner wobble)
    // Also detect self-closing loops where the tail passed near the start even if lifted slightly past it
    let cleaned_loop = trim_closed_loop_overshoot(&raw_pts, diag);
    let loop_first = cleaned_loop[0];
    let loop_last = *cleaned_loop.last().unwrap();
    let loop_gap = loop_first.dist(loop_last);
    let loop_bbox = points_bbox(&cleaned_loop);
    let loop_diag = (loop_bbox.w * loop_bbox.w + loop_bbox.h * loop_bbox.h)
        .sqrt()
        .max(1.0);

    let is_closed =
        (end_gap <= (diag * 0.38).max(24.0) || loop_gap <= (loop_diag * 0.34).max(24.0))
            && loop_bbox.w >= 12.0
            && loop_bbox.h >= 12.0;

    if is_closed {
        // Compute simplified polygon with multi-stage corner jitter & micro-edge cleanup
        let simp = extract_clean_polygon(&cleaned_loop, loop_diag);

        // Compute Circle / Ellipse radial fit error for comparison against polygons
        let cx = loop_bbox.x + loop_bbox.w * 0.5;
        let cy = loop_bbox.y + loop_bbox.h * 0.5;
        let rx = (loop_bbox.w * 0.5).max(1.0);
        let ry = (loop_bbox.h * 0.5).max(1.0);
        let mean_radial_err = cleaned_loop
            .iter()
            .map(|&p| {
                let nx = (p.x - cx) / rx;
                let ny = (p.y - cy) / ry;
                ((nx * nx + ny * ny).sqrt() - 1.0).abs()
            })
            .sum::<f32>()
            / cleaned_loop.len().max(1) as f32;

        // 2a. Triangle (3 clean corners, including 4-corner wobbly triangles collapsed to 3!)
        if simp.len() == 3 {
            let tri_err = percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92);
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
            if let Some(tri) = try_collapse_quad_to_triangle(&cleaned_loop, &simp, loop_diag) {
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
            let quad_err = percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92);
            let right_angles = count_near_right_angles(&simp, 28.0);
            if quad_err <= (loop_diag * 0.11).max(7.5) && right_angles >= 3 && mean_radial_err > 0.11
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
            let poly_err = percentile_dist_to_polygon(&cleaned_loop, &simp, 0.92);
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

/// Trims tiny pen-down / pen-up hook jitter (up to 6% of point count) from line endpoints.
fn trim_endpoint_hooks(pts: &[Point], diag: f32) -> Vec<Point> {
    if pts.len() < 12 {
        return pts.to_vec();
    }
    let trim_n = (pts.len() / 20).clamp(1, 3);
    let sub = &pts[trim_n..pts.len() - trim_n];
    if sub.len() >= 4 && sub[0].dist(*sub.last().unwrap()) >= diag * 0.55 {
        sub.to_vec()
    } else {
        pts.to_vec()
    }
}

/// If the tail of a closed stroke overshot past the start point, trims the overshoot tail cleanly.
fn trim_closed_loop_overshoot(pts: &[Point], diag: f32) -> Vec<Point> {
    if pts.len() < 12 {
        return pts.to_vec();
    }
    let start = pts[0];
    let n = pts.len();
    let search_from = (n * 65) / 100;
    let mut best_idx = n - 1;
    let mut best_dist = pts[n - 1].dist(start);
    for (i, &p) in pts.iter().enumerate().skip(search_from) {
        let d = p.dist(start);
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
    }
    if best_dist <= (diag * 0.18).max(16.0) && best_idx >= search_from && best_idx < n - 1 {
        pts[..=best_idx].to_vec()
    } else {
        pts.to_vec()
    }
}

/// Extracts a clean simplified closed polygon by running RDP, collapsing short "bug-spot"
/// micro-edges (corner hover fluctuations), and merging nearly-colinear vertices!
fn extract_clean_polygon(pts: &[Point], diag: f32) -> Vec<Point> {
    let mut closed = pts.to_vec();
    if closed.first().unwrap().dist(*closed.last().unwrap()) > 1.0 {
        closed.push(closed[0]);
    }
    let eps = (diag * 0.068).clamp(5.0, 22.0);
    let mut simp = rdp_simplify(&closed, eps);
    if simp.len() >= 2 && simp.first().unwrap().dist(*simp.last().unwrap()) <= eps * 1.5 {
        simp.pop();
    }

    // Iteratively remove micro-edges (corner wobble/hover bugs) and shallow elbows
    let perim = closed_perimeter(&simp).max(1.0);
    let min_edge = (perim * 0.095).max(14.0);
    simp = collapse_short_edges(&simp, min_edge);
    simp = merge_colinear_cycle(&simp, 28.0);
    simp = collapse_short_edges(&simp, min_edge);
    simp = merge_colinear_cycle(&simp, 26.0);
    simp
}

/// Collapses any edge shorter than `min_edge` by replacing its two endpoints with the exact
/// intersection of the two neighboring long edges (or their midpoint if nearly parallel).
fn collapse_short_edges(pts: &[Point], min_edge: f32) -> Vec<Point> {
    let mut cur = pts.to_vec();
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        // Find shortest edge
        let mut shortest_i = 0;
        let mut shortest_len = f32::MAX;
        for i in 0..n {
            let len = cur[i].dist(cur[(i + 1) % n]);
            if len < shortest_len {
                shortest_len = len;
                shortest_i = i;
            }
        }
        if shortest_len < min_edge {
            let i_prev = (shortest_i + n - 1) % n;
            let i_a = shortest_i;
            let i_b = (shortest_i + 1) % n;
            let i_next = (shortest_i + 2) % n;

            let mid = Point::new((cur[i_a].x + cur[i_b].x) * 0.5, (cur[i_a].y + cur[i_b].y) * 0.5);
            let snapped = line_intersection(cur[i_prev], cur[i_a], cur[i_b], cur[i_next])
                .filter(|&p| p.dist(mid) <= min_edge * 1.6)
                .unwrap_or(mid);

            cur[i_a] = snapped;
            cur.remove(i_b);
            changed = true;
        }
    }
    cur
}

/// Checks whether a 4-vertex polygon is actually a triangle with one corner-wobble/bug-spot
/// edge (e.g., shortest edge < 24% of perimeter OR one angle near 180°, AND collapsing to 3
/// vertices fits the stroke cleanly!).
fn try_collapse_quad_to_triangle(raw: &[Point], quad: &[Point], diag: f32) -> Option<Vec<Point>> {
    if quad.len() != 4 {
        return None;
    }
    let perim = closed_perimeter(quad).max(1.0);
    let mut best_tri: Option<(f32, Vec<Point>)> = None;

    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) % 4];
        let edge_len = a.dist(b);
        // Only consider collapsing an edge that is noticeably shorter than a real rectangle side
        // OR when the quad clearly doesn't have 3+ right angles
        let right_angles = count_near_right_angles(quad, 24.0);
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
            .filter(|&p| p.dist(mid) <= diag * 0.28)
            .unwrap_or(mid);

        let mut cand = Vec::with_capacity(3);
        for k in 0..4 {
            if k == i {
                cand.push(corner);
            } else if k != (i + 1) % 4 {
                cand.push(quad[k]);
            }
        }
        let err = percentile_dist_to_polygon(raw, &cand, 0.90);
        if err <= (diag * 0.095).max(7.0) {
            if best_tri.as_ref().is_none_or(|(be, _)| err < *be) {
                best_tri = Some((err, cand));
            }
        }
    }

    best_tri.map(|(_, tri)| tri)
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
    let mut thinned = Vec::with_capacity(stroke.points.len());
    thinned.push(stroke.points[0]);
    for &p in &stroke.points[1..stroke.points.len() - 1] {
        if thinned.last().unwrap().pos().dist(p.pos()) >= 2.2 {
            thinned.push(p);
        }
    }
    thinned.push(*stroke.points.last().unwrap());

    let mut pts = thinned;
    for _ in 0..2 {
        if pts.len() < 3 {
            break;
        }
        let mut next = Vec::with_capacity(pts.len() * 2);
        next.push(pts[0]);
        for win in pts.windows(2) {
            next.push(win[0].lerp(win[1], 0.25));
            next.push(win[0].lerp(win[1], 0.75));
        }
        next.push(*pts.last().unwrap());
        pts = next;
    }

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

fn polyline_length(pts: &[Point]) -> f32 {
    pts.windows(2).map(|w| w[0].dist(w[1])).sum()
}

fn points_bbox(pts: &[Point]) -> Rect {
    let mut min_x = pts[0].x;
    let mut max_x = pts[0].x;
    let mut min_y = pts[0].y;
    let mut max_y = pts[0].y;
    for &p in &pts[1..] {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Rect::from_ltrb(min_x, min_y, max_x, max_y)
}

fn point_to_segment_dist(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let l2 = dx * dx + dy * dy;
    if l2 < 1e-6 {
        return p.dist(a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0);
    let proj = Point::new(a.x + t * dx, a.y + t * dy);
    p.dist(proj)
}

fn rdp_simplify(pts: &[Point], eps: f32) -> Vec<Point> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let first = pts[0];
    let last = *pts.last().unwrap();
    let mut max_d = 0.0_f32;
    let mut idx = 0usize;
    for (i, &p) in pts.iter().enumerate().skip(1).take(pts.len() - 2) {
        let d = point_to_segment_dist(p, first, last);
        if d > max_d {
            max_d = d;
            idx = i;
        }
    }
    if max_d > eps {
        let mut left = rdp_simplify(&pts[..=idx], eps);
        let right = rdp_simplify(&pts[idx..], eps);
        left.pop();
        left.extend(right);
        left
    } else {
        vec![first, last]
    }
}

fn merge_colinear_cycle(pts: &[Point], colinear_deg_tol: f32) -> Vec<Point> {
    if pts.len() <= 3 {
        return pts.to_vec();
    }
    let mut cur = pts.to_vec();
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        for i in 0..n {
            let prev = cur[(i + n - 1) % n];
            let mid = cur[i];
            let next = cur[(i + 1) % n];
            let v1 = Point::new(mid.x - prev.x, mid.y - prev.y);
            let v2 = Point::new(next.x - mid.x, next.y - mid.y);
            let l1 = (v1.x * v1.x + v1.y * v1.y).sqrt();
            let l2 = (v2.x * v2.x + v2.y * v2.y).sqrt();
            if l1 < 4.0 || l2 < 4.0 {
                cur.remove(i);
                changed = true;
                break;
            }
            let cos_a = ((v1.x * v2.x + v1.y * v2.y) / (l1 * l2)).clamp(-1.0, 1.0);
            let turn_deg = cos_a.acos().to_degrees();
            if turn_deg <= colinear_deg_tol {
                cur.remove(i);
                changed = true;
                break;
            }
        }
    }
    cur
}

/// Computes the `q`-th percentile distance from stroke points to the polygon outline
/// (robust against isolated 1-2 sample pen-hover glitches!).
fn percentile_dist_to_polygon(pts: &[Point], poly: &[Point], q: f32) -> f32 {
    let n = poly.len();
    if n < 2 || pts.is_empty() {
        return f32::MAX;
    }
    let mut dists: Vec<f32> = pts
        .iter()
        .map(|&p| {
            let mut best = f32::MAX;
            for i in 0..n {
                let a = poly[i];
                let b = poly[(i + 1) % n];
                best = best.min(point_to_segment_dist(p, a, b));
            }
            best
        })
        .collect();
    dists.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((dists.len() - 1) as f32 * q.clamp(0.5, 1.0)).round() as usize;
    dists[idx]
}

fn count_near_right_angles(poly: &[Point], deg_tol: f32) -> usize {
    let n = poly.len();
    let mut count = 0;
    for i in 0..n {
        let prev = poly[(i + n - 1) % n];
        let mid = poly[i];
        let next = poly[(i + 1) % n];
        let v1 = Point::new(prev.x - mid.x, prev.y - mid.y);
        let v2 = Point::new(next.x - mid.x, next.y - mid.y);
        let l1 = (v1.x * v1.x + v1.y * v1.y).sqrt().max(1e-4);
        let l2 = (v2.x * v2.x + v2.y * v2.y).sqrt().max(1e-4);
        let cos_a = ((v1.x * v2.x + v1.y * v2.y) / (l1 * l2)).clamp(-1.0, 1.0);
        let deg = cos_a.acos().to_degrees();
        if (deg - 90.0).abs() <= deg_tol {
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
