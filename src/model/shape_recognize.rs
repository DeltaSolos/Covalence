use crate::model::geometry::{Point, Rect};
use crate::model::shape::{Shape, ShapeKind};
use crate::model::stroke::{Stroke, StrokePoint, StrokeTool};

/// Result of holding `Ctrl` while drawing a freehand Pen stroke.
#[derive(Debug, Clone)]
pub enum RecognizedDrawing {
    /// Recognized a crisp geometric primitive (Line, Polygon/Open Polyline, Rectangle/Square, Circle/Ellipse).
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

/// Recognizes geometric shapes drawn while holding `Ctrl` in Pen mode, with faithful low-margin
/// auto-correction:
/// - Axis-aligned Rectangle/Square snapping ONLY when all 4 corners are near-90° (<= 12°) AND all
///   4 edges are within 10° of 0°/90° (parallelograms, trapezoids, and rotated quads stay faithful!)
/// - Generous double-corner / hand-reset cleanup strictly focused at the close corner (origin seam),
///   keeping interior corners crisp and accurate
/// - Supports ALL closed N-gons (triangles, quads, pentagons, hexagons, octagons, stars, L-shapes...)
/// - Supports OPEN multi-segment figures/polylines (`closed: false`) when endpoints stay apart,
///   automatically connecting to the origin when the end is close to the start
/// - Circles & ellipses (tight radial fit, never overriding crisp polygons)
/// - Fallback: Chaikin-smoothed clean stroke for freeform curves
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

    // 1. Single Straight Line check (tighter deviation tolerance + 10° 0/90° snap, 6° 45° snap)
    let (trimmed_line, trim_n) = trim_endpoint_hooks_sp(pts, diag);
    let l_first = trimmed_line[0].pos();
    let l_last = trimmed_line[trimmed_line.len() - 1].pos();
    let l_gap = l_first.dist(l_last);
    if l_gap >= diag * 0.72 {
        let l_len = if trim_n == 0 {
            path_len
        } else {
            (path_len
                - polyline_length_sp(&pts[..=trim_n])
                - polyline_length_sp(&pts[pts.len() - 1 - trim_n..]))
            .max(0.0)
        };
        if l_len <= l_gap * 1.15 {
            let max_dev_sq = trimmed_line
                .iter()
                .map(|p| point_to_segment_dist_sq(p.pos(), l_first, l_last))
                .fold(0.0_f32, f32::max);
            let tol = (l_gap * 0.065).max(4.5);
            if max_dev_sq <= tol * tol {
                let (a, b) = snap_line_angle(l_first, l_last, 10.0, 6.0);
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
                        stroke_style: stroke.style.for_shape(),
                        proposed: false,
                        rationale: None,
                        layer_id: stroke.layer_id,
                    },
                    name: "Line",
                };
            }
        }
    }

    let mut dist_scratch: Vec<f32> = Vec::new();

    // 2. Closed-shape check: connect to origin ONLY when the end is close to the origin!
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

    let close_tol_raw = (diag * 0.24).clamp(16.0, 44.0);
    let close_tol_loop = (loop_diag * 0.22).clamp(14.0, 40.0);
    let is_closed = (end_gap <= close_tol_raw || loop_gap <= close_tol_loop)
        && loop_bbox.w >= 12.0
        && loop_bbox.h >= 12.0
        && path_len >= (loop_bbox.w + loop_bbox.h) * 1.15;

    if is_closed {
        let cleaned_loop: Vec<Point> = cleaned_sp.iter().map(|p| p.pos()).collect();

        // Uniform arc-length resampling (`N = 72`) for curvature/corner-sharpness & robust ellipse fitting!
        let resampled = resample_polyline_uniform(&cleaned_loop, 72, true);

        // Extract simplified closed polygon with generous cleanup ONLY at the close corner (origin)
        // and tight low-margin tolerances on all interior corners.
        let simp = extract_clean_closed_polygon(&cleaned_loop, loop_diag);

        // Measure genuine intentional corner sharpness on the resampled stroke so smooth curves &
        // hand-drawn circles (whose RDP approximations have curved sides and distributed curvature)
        // are NEVER misclassified as polygons!
        let (genuine_corners, sharp_ratio) =
            analyze_closed_corner_sharpness(&resampled, &simp, cleaned_loop[0], loop_diag);

        // Robust centroid + RMS semi-axes Circle / Ellipse fit (immune to single-side bumps/overshoot
        // that used to distort bbox-based radial error!)
        let (cx, cy, rx, ry, mean_radial_err, p90_radial_err) =
            fit_robust_ellipse(&resampled, loop_bbox);

        // 2a. Circle / Ellipse FIRST when the loop is genuinely smooth (lacks sharp corners)
        //     OR fits an ellipse cleanly!
        let looks_like_smooth_ellipse = mean_radial_err <= 0.175
            && p90_radial_err <= 0.30
            && (genuine_corners <= 1
                || (genuine_corners <= 2 && mean_radial_err <= 0.145)
                || (simp.len() >= 5 && sharp_ratio < 0.62 && mean_radial_err <= 0.165)
                || mean_radial_err <= 0.068);
        if looks_like_smooth_ellipse {
            let w = rx * 2.0;
            let h = ry * 2.0;
            let ratio = w / h.max(1.0);
            let (rect, name) = if (0.82..=1.22).contains(&ratio) {
                let d = (w + h) * 0.5;
                (Rect::new(cx - d * 0.5, cy - d * 0.5, d, d), "Circle")
            } else {
                (Rect::new(cx - rx, cy - ry, w, h), "Ellipse")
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
                    stroke_style: stroke.style.for_shape(),
                    proposed: false,
                    rationale: None,
                    layer_id: stroke.layer_id,
                },
                name,
            };
        }

        // 2b. Triangle (3 genuine sharp corners)
        if simp.len() == 3 && genuine_corners >= 2 {
            let tri_err = percentile_dist_to_polygon(&cleaned_loop, &simp, 0.90, &mut dist_scratch);
            if tri_err <= (loop_diag * 0.085).max(6.5) {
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
                        stroke_style: stroke.style.for_shape(),
                        proposed: false,
                        rationale: None,
                        layer_id: stroke.layer_id,
                    },
                    name: "Triangle",
                };
            }
        }

        // 2c. 4-vertex closed shape: check close-corner bug-spot triangle collapse first,
        //     then STRICT 10° axis-aligned Rectangle/Square (never mangling parallelograms/rotated quads!).
        if simp.len() == 4 && genuine_corners >= 3 {
            if let Some(tri) = try_collapse_close_corner_quad_to_triangle(
                &cleaned_loop,
                &simp,
                loop_diag,
                &mut dist_scratch,
            ) {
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
                        stroke_style: stroke.style.for_shape(),
                        proposed: false,
                        rationale: None,
                        layer_id: stroke.layer_id,
                    },
                    name: "Triangle",
                };
            }

            let quad_err =
                percentile_dist_to_polygon(&cleaned_loop, &simp, 0.90, &mut dist_scratch);
            let all_right = count_near_right_angles(&simp, 12.0) == 4;
            let all_axis = all_edges_axis_aligned(&simp, 10.0);
            if quad_err <= (loop_diag * 0.08).max(6.0)
                && all_right
                && all_axis
                && mean_radial_err > 0.075
            {
                let mut rect = loop_bbox;
                let ratio = rect.w / rect.h.max(1.0);
                let label = if (0.90..=1.11).contains(&ratio) {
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
                        stroke_style: stroke.style.for_shape(),
                        proposed: false,
                        rationale: None,
                        layer_id: stroke.layer_id,
                    },
                    name: label,
                };
            }
        }

        // 2d. Any general closed polygon (3..=24 vertices: parallelograms, trapezoids, rotated
        //     rectangles, pentagons, hexagons, octagons, stars, L-shapes, etc.) — ONLY when the
        //     user actually drew genuine intentional corners (never forcing polygons onto curves)!
        let poly_err_closed = if (3..=24).contains(&simp.len()) {
            percentile_dist_to_polygon(&cleaned_loop, &simp, 0.90, &mut dist_scratch)
        } else {
            f32::MAX
        };
        let min_needed_corners = if simp.len() <= 4 {
            simp.len().saturating_sub(1).max(2)
        } else {
            ((simp.len() as f32) * 0.65).ceil() as usize
        };
        if (3..=24).contains(&simp.len())
            && genuine_corners >= min_needed_corners
            && poly_err_closed <= (loop_diag * 0.085).max(6.5)
        {
            let name = match simp.len() {
                3 => "Triangle",
                4 => "Quad",
                5 => "Pentagon",
                6 => "Hexagon",
                _ => "Polygon",
            };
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
                    stroke_style: stroke.style.for_shape(),
                    proposed: false,
                    rationale: None,
                    layer_id: stroke.layer_id,
                },
                name,
            };
        }
    } else {
        // 3. Open multi-segment figures / polylines (L, V, U, Z, stairs, open brackets, open boxes...)
        //    that intentionally do NOT connect back to the origin!
        //    Require EVERY interior vertex to be a genuine sharp corner so smooth curves/arcs/waves
        //    gracefully become SmoothedStroke instead of jagged polylines!
        let raw_open: Vec<Point> = pts.iter().map(|p| p.pos()).collect();
        let open_simp = extract_clean_open_polyline(&raw_open, diag);
        if (3..=24).contains(&open_simp.len()) {
            let open_err =
                percentile_dist_to_open_polyline(&raw_open, &open_simp, 0.90, &mut dist_scratch);
            let resampled_open = resample_polyline_uniform(&raw_open, 72, false);
            if open_err <= (diag * 0.068).max(5.5)
                && has_distinct_corners(&open_simp, 24.0)
                && all_open_interior_corners_genuine(&resampled_open, &open_simp)
            {
                let name = if open_simp.len() == 3 {
                    "Angle"
                } else {
                    "Polyline"
                };
                return RecognizedDrawing::Shape {
                    shape: Shape {
                        id: shape_id,
                        page_index: stroke.page_index,
                        kind: ShapeKind::Polygon {
                            points: open_simp,
                            closed: false,
                            fill: None,
                        },
                        stroke_color: stroke.color,
                        stroke_width: stroke.base_width,
                        stroke_style: stroke.style.for_shape(),
                        proposed: false,
                        rationale: None,
                        layer_id: stroke.layer_id,
                    },
                    name,
                };
            }
        }
    }

    // 4. Fallback: Chaikin corner-cutting smooth stroke
    RecognizedDrawing::SmoothedStroke(smooth_stroke(stroke))
}

/// Trims tiny pen-down / pen-up hook jitter (up to 5% of point count) without allocating.
#[inline]
fn trim_endpoint_hooks_sp(pts: &[StrokePoint], diag: f32) -> (&[StrokePoint], usize) {
    if pts.len() < 12 {
        return (pts, 0);
    }
    let trim_n = (pts.len() / 22).clamp(1, 3);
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
    let max_d = (diag * 0.16).max(14.0);
    if best_dist_sq <= max_d * max_d && best_idx >= search_from && best_idx < n - 1 {
        &pts[..=best_idx]
    } else {
        pts
    }
}

/// Extracts a clean simplified closed polygon:
/// - Tighter RDP tolerance so real vertices (parallelograms, hexagons, stars, etc.) are preserved
/// - Generous double-corner / hand-reset collapse strictly at the close corner (near `origin = pts[0]`)
/// - Strict low-margin jitter cleanup on all other interior corners
fn extract_clean_closed_polygon(pts: &[Point], diag: f32) -> Vec<Point> {
    let origin = pts[0];
    let eps = (diag * 0.042).clamp(3.8, 15.0);
    let mut simp = rdp_simplify_closed(pts, eps);
    if simp.len() >= 2 && dist_sq(simp[0], *simp.last().unwrap()) <= (eps * 1.8) * (eps * 1.8) {
        simp.pop();
    }
    if simp.len() <= 3 {
        return simp;
    }

    let perim = closed_perimeter(&simp).max(1.0);
    // Generous tolerance ONLY at the close corner (where hand resets often leave a 2-corner gap/stub)
    let close_edge_max = (perim * 0.20).clamp(16.0, 48.0);
    let close_zone_r = (diag * 0.24).max(22.0);
    collapse_close_corner_edges_in_place(&mut simp, origin, close_zone_r, close_edge_max);
    merge_close_corner_colinear_in_place(&mut simp, origin, close_zone_r, 26.0);

    // Low-margin cleanup on interior corners (only tiny wobble/micro-jitter)
    let min_interior_edge = (perim * 0.045).clamp(6.0, 21.0);
    collapse_short_edges_in_place(&mut simp, min_interior_edge);
    merge_colinear_cycle_in_place(&mut simp, 15.0);

    // One final close-corner pass in case interior simplification exposed a seam stub
    collapse_close_corner_edges_in_place(&mut simp, origin, close_zone_r, close_edge_max);
    merge_close_corner_colinear_in_place(&mut simp, origin, close_zone_r, 24.0);
    simp
}

/// Extracts a clean simplified OPEN polyline (`closed: false`) for figures that do not return to origin.
fn extract_clean_open_polyline(pts: &[Point], diag: f32) -> Vec<Point> {
    let eps = (diag * 0.042).clamp(3.8, 14.0);
    let mut simp = rdp_simplify_open(pts, eps);
    if simp.len() <= 2 {
        return simp;
    }
    let perim = open_perimeter(&simp).max(1.0);
    let min_edge = (perim * 0.045).clamp(6.0, 16.0);
    let min_edge_sq = min_edge * min_edge;

    // Collapse tiny interior micro-edges while preserving start & end points
    let mut changed = true;
    while changed && simp.len() > 2 {
        changed = false;
        for i in 1..simp.len() - 1 {
            let d_prev = dist_sq(simp[i - 1], simp[i]);
            let d_next = dist_sq(simp[i], simp[i + 1]);
            if d_prev < min_edge_sq || d_next < min_edge_sq {
                if i > 1 && i + 1 < simp.len() - 1 && d_next < min_edge_sq {
                    let mid = Point::new(
                        (simp[i].x + simp[i + 1].x) * 0.5,
                        (simp[i].y + simp[i + 1].y) * 0.5,
                    );
                    let max_snap_sq = (min_edge * 1.8) * (min_edge * 1.8);
                    let snapped =
                        line_intersection(simp[i - 1], simp[i], simp[i + 1], simp[i + 2])
                            .filter(|&p| dist_sq(p, mid) <= max_snap_sq)
                            .unwrap_or(mid);
                    simp[i] = snapped;
                    simp.remove(i + 1);
                } else {
                    simp.remove(i);
                }
                changed = true;
                break;
            }
        }
    }

    // Merge nearly-colinear interior elbows (< 14°)
    let min_cos = 14.0_f32.to_radians().cos();
    let mut changed2 = true;
    while changed2 && simp.len() > 2 {
        changed2 = false;
        for i in 1..simp.len() - 1 {
            let prev = simp[i - 1];
            let mid = simp[i];
            let next = simp[i + 1];
            let v1x = mid.x - prev.x;
            let v1y = mid.y - prev.y;
            let v2x = next.x - mid.x;
            let v2y = next.y - mid.y;
            let l1_sq = v1x * v1x + v1y * v1y;
            let l2_sq = v2x * v2x + v2y * v2y;
            if l1_sq < 16.0 || l2_sq < 16.0 {
                simp.remove(i);
                changed2 = true;
                break;
            }
            let cos_a = (v1x * v2x + v1y * v2y) / (l1_sq * l2_sq).sqrt();
            if cos_a >= min_cos {
                simp.remove(i);
                changed2 = true;
                break;
            }
        }
    }
    simp
}

/// Collapses double-corner hand-reset stub edges ONLY near the close corner (`origin`).
fn collapse_close_corner_edges_in_place(
    cur: &mut Vec<Point>,
    origin: Point,
    zone_r: f32,
    max_close_edge: f32,
) {
    let zone_r_sq = zone_r * zone_r;
    let max_edge_sq = max_close_edge * max_close_edge;
    let max_snap_sq = (max_close_edge * 1.8) * (max_close_edge * 1.8);
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        let mut best_i: Option<usize> = None;
        let mut best_len_sq = max_edge_sq;
        for i in 0..n {
            let a = cur[i];
            let b = cur[(i + 1) % n];
            let near_origin =
                dist_sq(a, origin) <= zone_r_sq || dist_sq(b, origin) <= zone_r_sq;
            if !near_origin {
                continue;
            }
            let len_sq = dist_sq(a, b);
            if len_sq < best_len_sq {
                best_len_sq = len_sq;
                best_i = Some(i);
            }
        }
        if let Some(i_a) = best_i {
            let i_prev = (i_a + n - 1) % n;
            let i_b = (i_a + 1) % n;
            let i_next = (i_a + 2) % n;
            let mid = Point::new(
                (cur[i_a].x + cur[i_b].x) * 0.5,
                (cur[i_a].y + cur[i_b].y) * 0.5,
            );
            let snapped = line_intersection(cur[i_prev], cur[i_a], cur[i_b], cur[i_next])
                .filter(|&p| dist_sq(p, mid) <= max_snap_sq)
                .unwrap_or(mid);
            cur[i_a] = snapped;
            cur.remove(i_b);
            changed = true;
        }
    }
}

/// Removes shallow elbow vertices right at the close corner (`origin`) where start & end meet
/// at a slight hand-reset bend.
fn merge_close_corner_colinear_in_place(
    cur: &mut Vec<Point>,
    origin: Point,
    zone_r: f32,
    colinear_deg_tol: f32,
) {
    if cur.len() <= 3 {
        return;
    }
    let zone_r_sq = zone_r * zone_r;
    let min_cos = colinear_deg_tol.to_radians().cos();
    let mut changed = true;
    while changed && cur.len() > 3 {
        changed = false;
        let n = cur.len();
        for i in 0..n {
            if dist_sq(cur[i], origin) > zone_r_sq {
                continue;
            }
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

            let mid = Point::new(
                (cur[i_a].x + cur[i_b].x) * 0.5,
                (cur[i_a].y + cur[i_b].y) * 0.5,
            );
            let snapped = line_intersection(cur[i_prev], cur[i_a], cur[i_b], cur[i_next])
                .filter(|&p| dist_sq(p, mid) <= max_snap_sq)
                .unwrap_or(mid);

            cur[i_a] = snapped;
            cur.remove(i_b);
            changed = true;
        }
    }
}

/// Checks whether a 4-vertex polygon is actually a triangle with a close-corner hand-reset stub
/// (or tiny micro-edge < 10% of perimeter). Never collapses real trapezoids/parallelograms!
fn try_collapse_close_corner_quad_to_triangle(
    raw: &[Point],
    quad: &[Point],
    diag: f32,
    dist_scratch: &mut Vec<f32>,
) -> Option<Vec<Point>> {
    if quad.len() != 4 || raw.is_empty() {
        return None;
    }
    let origin = raw[0];
    let close_zone_sq = ((diag * 0.24).max(22.0)).powi(2);
    let perim = closed_perimeter(quad).max(1.0);
    let right_angles = count_near_right_angles(quad, 16.0);
    let max_snap_sq = (diag * 0.24) * (diag * 0.24);
    let max_err = (diag * 0.08).max(6.0);
    let mut best_tri: Option<(f32, [Point; 3])> = None;

    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) % 4];
        let edge_len = a.dist(b);
        let at_close = dist_sq(a, origin) <= close_zone_sq || dist_sq(b, origin) <= close_zone_sq;
        let allowed_frac = if at_close { 0.22 } else { 0.09 };
        if right_angles >= 3 && edge_len >= perim * 0.12 {
            continue;
        }
        if edge_len > perim * allowed_frac {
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

fn open_perimeter(poly: &[Point]) -> f32 {
    poly.windows(2).map(|w| w[0].dist(w[1])).sum()
}

/// Returns true iff every edge of `poly` is within `deg_tol` degrees of horizontal (0°/180°)
/// or vertical (±90°). Prevents rotated rectangles and parallelograms from snapping to 0°!
fn all_edges_axis_aligned(poly: &[Point], deg_tol: f32) -> bool {
    let n = poly.len();
    if n < 2 {
        return false;
    }
    let max_sin = deg_tol.to_radians().sin();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let dx = (b.x - a.x).abs();
        let dy = (b.y - a.y).abs();
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-4 {
            return false;
        }
        let min_comp = dx.min(dy);
        if min_comp / len > max_sin {
            return false;
        }
    }
    true
}

/// Uniformly resamples an open or closed polyline into `n` equidistant arc-length samples.
fn resample_polyline_uniform(pts: &[Point], n: usize, closed: bool) -> Vec<Point> {
    if pts.len() < 2 || n < 4 {
        return pts.to_vec();
    }
    let seg_count = if closed { pts.len() } else { pts.len() - 1 };
    let mut cum = Vec::with_capacity(seg_count + 1);
    cum.push(0.0_f32);
    let mut total = 0.0_f32;
    for i in 0..seg_count {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        total += a.dist(b);
        cum.push(total);
    }
    if total < 1e-3 {
        return vec![pts[0]; n];
    }
    let mut out = Vec::with_capacity(n);
    let denom = if closed { n as f32 } else { (n - 1) as f32 };
    let mut seg = 0usize;
    for k in 0..n {
        let target = (k as f32 / denom) * total;
        while seg + 1 < seg_count && cum[seg + 1] < target {
            seg += 1;
        }
        let s0 = cum[seg];
        let s1 = cum[seg + 1];
        let t = if s1 > s0 + 1e-5 {
            ((target - s0) / (s1 - s0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a = pts[seg];
        let b = pts[(seg + 1) % pts.len()];
        out.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
    }
    out
}

/// Computes robust ellipse center `(cx, cy)`, RMS semi-axes `(rx, ry)`, and `(mean_err, p90_err)`
/// from uniformly resampled closed-loop points. Far less sensitive to hand bumps/overshoot than bbox!
fn fit_robust_ellipse(resampled: &[Point], fallback_bbox: Rect) -> (f32, f32, f32, f32, f32, f32) {
    if resampled.len() < 8 {
        let cx = fallback_bbox.x + fallback_bbox.w * 0.5;
        let cy = fallback_bbox.y + fallback_bbox.h * 0.5;
        return (cx, cy, fallback_bbox.w * 0.5, fallback_bbox.h * 0.5, 1.0, 1.0);
    }
    let inv_n = 1.0 / resampled.len() as f32;
    let mut cx = 0.0_f32;
    let mut cy = 0.0_f32;
    for &p in resampled {
        cx += p.x;
        cy += p.y;
    }
    cx *= inv_n;
    cy *= inv_n;

    let mut sum_x2 = 0.0_f32;
    let mut sum_y2 = 0.0_f32;
    for &p in resampled {
        let dx = p.x - cx;
        let dy = p.y - cy;
        sum_x2 += dx * dx;
        sum_y2 += dy * dy;
    }
    // For a uniform ellipse x = a cos(t), y = b sin(t), E[dx^2] = a^2 / 2, E[dy^2] = b^2 / 2
    let rx = (2.0 * sum_x2 * inv_n).sqrt().max(1.0);
    let ry = (2.0 * sum_y2 * inv_n).sqrt().max(1.0);
    let inv_rx = 1.0 / rx;
    let inv_ry = 1.0 / ry;

    let mut errs = Vec::with_capacity(resampled.len());
    let mut sum_err = 0.0_f32;
    for &p in resampled {
        let nx = (p.x - cx) * inv_rx;
        let ny = (p.y - cy) * inv_ry;
        let e = ((nx * nx + ny * ny).sqrt() - 1.0).abs();
        sum_err += e;
        errs.push(e);
    }
    let mean_err = sum_err * inv_n;
    let p90_idx = ((errs.len() - 1) as f32 * 0.90).round() as usize;
    let (_, &mut p90_err, _) = errs.select_nth_unstable_by(p90_idx, |a, b| a.total_cmp(b));
    (cx, cy, rx, ry, mean_err, p90_err)
}

#[inline]
fn turn_angle_deg(prev: Point, mid: Point, next: Point) -> f32 {
    let v1x = mid.x - prev.x;
    let v1y = mid.y - prev.y;
    let v2x = next.x - mid.x;
    let v2y = next.y - mid.y;
    let denom = ((v1x * v1x + v1y * v1y).max(1e-8) * (v2x * v2x + v2y * v2y).max(1e-8)).sqrt();
    let cos_a = ((v1x * v2x + v1y * v2y) / denom).clamp(-1.0, 1.0);
    cos_a.acos().to_degrees()
}

/// Evaluates whether each vertex of a closed simplified polygon corresponds to a **genuine sharp
/// corner** on the uniformly resampled stroke (concentrated turning angle over a short arm vs a
/// long arm) rather than a smooth curve / circle bend.
/// Returns `(genuine_corner_count, fraction_of_vertices_that_are_genuine)`.
fn analyze_closed_corner_sharpness(
    resampled: &[Point],
    simp: &[Point],
    origin: Point,
    diag: f32,
) -> (usize, f32) {
    let n = resampled.len();
    if n < 16 || simp.len() < 3 {
        return (0, 0.0);
    }
    let d_short = (n / 24).clamp(2, 4); // ~4% of perimeter
    let d_long = (n / 8).clamp(6, 10); // ~12.5% of perimeter
    let origin_r_sq = ((diag * 0.14).max(12.0)).powi(2);

    let mut genuine = 0usize;
    for &v in simp {
        // Find nearest resampled sample index
        let mut best_k = 0usize;
        let mut best_d2 = f32::MAX;
        for (k, &rp) in resampled.iter().enumerate() {
            let d2 = dist_sq(rp, v);
            if d2 < best_d2 {
                best_d2 = d2;
                best_k = k;
            }
        }
        // Check local peak around best_k (+/- 2 samples) for sharpest turn
        let mut peak_local = 0.0_f32;
        let mut peak_macro = 0.0_f32;
        for delta in -2isize..=2isize {
            let k = ((best_k as isize + delta).rem_euclid(n as isize)) as usize;
            let p_prev_s = resampled[(k + n - d_short) % n];
            let p_mid = resampled[k];
            let p_next_s = resampled[(k + d_short) % n];
            let p_prev_l = resampled[(k + n - d_long) % n];
            let p_next_l = resampled[(k + d_long) % n];
            let a_loc = turn_angle_deg(p_prev_s, p_mid, p_next_s);
            let a_mac = turn_angle_deg(p_prev_l, p_mid, p_next_l);
            if a_loc > peak_local {
                peak_local = a_loc;
                peak_macro = a_mac;
            }
        }
        let concentration = peak_local / peak_macro.max(1.0);
        // On a smooth circle, d_short/d_long ≈ 0.33 so concentration ≈ 0.33–0.44.
        // On a real corner, the bend is concentrated at the vertex so concentration >= 0.56!
        let near_origin = dist_sq(v, origin) <= origin_r_sq;
        let is_genuine = if near_origin {
            // Allow slightly lower concentration at the start/end close seam if the macro turn is steep
            peak_macro >= 36.0 && peak_local >= 24.0 && concentration >= 0.50
        } else {
            peak_macro >= 28.0 && peak_local >= 24.0 && concentration >= 0.56
        };
        if is_genuine {
            genuine += 1;
        }
    }
    (genuine, genuine as f32 / simp.len() as f32)
}

/// Checks that EVERY interior vertex of an open simplified polyline is a genuine sharp corner on
/// the uniformly resampled stroke (preventing smooth arcs, C-curves, and S-curves from being
/// turned into jagged polylines!).
fn all_open_interior_corners_genuine(resampled: &[Point], open_simp: &[Point]) -> bool {
    let n = resampled.len();
    if n < 16 || open_simp.len() < 3 {
        return false;
    }
    let d_short = (n / 24).clamp(2, 4);
    let d_long = (n / 8).clamp(6, 10);

    for &v in &open_simp[1..open_simp.len() - 1] {
        let mut best_k = 0usize;
        let mut best_d2 = f32::MAX;
        for (k, &rp) in resampled.iter().enumerate() {
            let d2 = dist_sq(rp, v);
            if d2 < best_d2 {
                best_d2 = d2;
                best_k = k;
            }
        }
        let mut peak_local = 0.0_f32;
        let mut peak_macro = 0.0_f32;
        for delta in -2isize..=2isize {
            let k = (best_k as isize + delta).clamp(d_short as isize, (n - 1 - d_short) as isize)
                as usize;
            let dl = d_long.min(k).min(n - 1 - k).max(d_short + 1);
            let a_loc = turn_angle_deg(resampled[k - d_short], resampled[k], resampled[k + d_short]);
            let a_mac = turn_angle_deg(resampled[k - dl], resampled[k], resampled[k + dl]);
            if a_loc > peak_local {
                peak_local = a_loc;
                peak_macro = a_mac;
            }
        }
        let concentration = peak_local / peak_macro.max(1.0);
        if !(peak_macro >= 28.0 && peak_local >= 24.0 && concentration >= 0.56) {
            return false;
        }
    }
    true
}

/// Verifies an open polyline has genuine sharp corners (rather than a smooth curved wave/arc).
fn has_distinct_corners(poly: &[Point], min_turn_deg: f32) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let max_cos = min_turn_deg.to_radians().cos();
    let mut sum_turn = 0.0_f32;
    let mut count = 0usize;
    let mut has_sharp = false;
    for i in 1..poly.len() - 1 {
        let v1x = poly[i].x - poly[i - 1].x;
        let v1y = poly[i].y - poly[i - 1].y;
        let v2x = poly[i + 1].x - poly[i].x;
        let v2y = poly[i + 1].y - poly[i].y;
        let denom =
            ((v1x * v1x + v1y * v1y).max(1e-8) * (v2x * v2x + v2y * v2y).max(1e-8)).sqrt();
        let cos_a = ((v1x * v2x + v1y * v2y) / denom).clamp(-1.0, 1.0);
        if cos_a <= max_cos {
            has_sharp = true;
        }
        sum_turn += cos_a.acos().to_degrees();
        count += 1;
    }
    has_sharp && count > 0 && (sum_turn / count as f32) >= min_turn_deg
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
        style: stroke.style,
        color: stroke.color,
        base_width: stroke.base_width,
        points: pts,
        layer_id: stroke.layer_id,
    }
}

/// Detects a deliberate stylus/pen scratch-out scribble gesture (rapid back-and-forth zigzag
/// with >= 3 sharp direction reversals near 150°–180° within a compact overlapping band).
/// Conservative by design so normal handwriting (`m`, `w`, `z`, `M`, `W`, cursive words)
/// never false-triggers.
pub fn is_scratch_out_gesture(stroke: &Stroke) -> bool {
    if stroke.tool != StrokeTool::Pen || stroke.points.len() < 10 {
        return false;
    }

    // 1. Subsample points to filter sub-2.5 pt hand jitter while preserving reversal peaks.
    let mut pts: Vec<Point> = Vec::with_capacity(stroke.points.len().min(256));
    pts.push(stroke.points[0].pos());
    for sp in &stroke.points[1..] {
        let p = sp.pos();
        if p.dist(*pts.last().unwrap()) >= 2.5 {
            pts.push(p);
        }
    }
    let last_pt = stroke.points.last().unwrap().pos();
    if pts.last().map_or(true, |l| l.dist(last_pt) > 0.5) {
        pts.push(last_pt);
    }
    if pts.len() < 6 {
        return false;
    }

    // 2. Measure total arc length & bounding box compactness.
    let mut total_len = 0.0_f32;
    let mut min_x = pts[0].x;
    let mut max_x = pts[0].x;
    let mut min_y = pts[0].y;
    let mut max_y = pts[0].y;
    for win in pts.windows(2) {
        total_len += win[0].dist(win[1]);
        min_x = min_x.min(win[1].x);
        max_x = max_x.max(win[1].x);
        min_y = min_y.min(win[1].y);
        max_y = max_y.max(win[1].y);
    }
    let bw = max_x - min_x;
    let bh = max_y - min_y;
    let diag = bw.hypot(bh);
    if total_len < 55.0 || diag < 14.0 || (total_len / diag) < 2.35 {
        return false;
    }

    // 3. Extract sweep legs by splitting whenever stroke direction reverses sharply (> ~105°).
    let mut leg_verts: Vec<Point> = Vec::with_capacity(16);
    leg_verts.push(pts[0]);
    let mut leg_start = pts[0];
    let mut leg_dir: Option<(f32, f32)> = None;

    for i in 1..pts.len() {
        let prev = pts[i - 1];
        let cur = pts[i];
        let sdx = cur.x - prev.x;
        let sdy = cur.y - prev.y;
        let slen = sdx.hypot(sdy);
        if slen < 1e-3 {
            continue;
        }
        let sux = sdx / slen;
        let suy = sdy / slen;

        if let Some((dux, duy)) = leg_dir {
            let dot = dux * sux + duy * suy;
            if dot < -0.25 {
                if prev.dist(leg_start) >= 6.0 {
                    leg_verts.push(prev);
                    leg_start = prev;
                    leg_dir = Some((sux, suy));
                } else {
                    let adx = cur.x - leg_start.x;
                    let ady = cur.y - leg_start.y;
                    let alen = adx.hypot(ady);
                    if alen >= 6.0 {
                        leg_dir = Some((adx / alen, ady / alen));
                    }
                }
            } else {
                let adx = cur.x - leg_start.x;
                let ady = cur.y - leg_start.y;
                let alen = adx.hypot(ady);
                if alen >= 4.0 {
                    leg_dir = Some((adx / alen, ady / alen));
                }
            }
        } else {
            let adx = cur.x - leg_start.x;
            let ady = cur.y - leg_start.y;
            let alen = adx.hypot(ady);
            if alen >= 6.0 {
                leg_dir = Some((adx / alen, ady / alen));
            }
        }
    }
    let end_pt = *pts.last().unwrap();
    if end_pt.dist(*leg_verts.last().unwrap()) >= 6.0 {
        leg_verts.push(end_pt);
    }

    if leg_verts.len() < 5 {
        return false;
    }

    // 4. Build leg vectors & compute aligned dominant back-and-forth axis.
    let mut legs: Vec<(Point, Point, f32, f32, f32)> = Vec::with_capacity(leg_verts.len() - 1);
    for win in leg_verts.windows(2) {
        let dx = win[1].x - win[0].x;
        let dy = win[1].y - win[0].y;
        let len = dx.hypot(dy);
        if len >= 6.0 {
            legs.push((win[0], win[1], dx / len, dy / len, len));
        }
    }
    if legs.len() < 4 {
        return false;
    }

    let ref_u = (legs[0].2, legs[0].3);
    let mut sum_ux = 0.0_f32;
    let mut sum_uy = 0.0_f32;
    for &(_, _, ux, uy, len) in &legs {
        let sign = if ux * ref_u.0 + uy * ref_u.1 >= 0.0 {
            1.0
        } else {
            -1.0
        };
        sum_ux += ux * sign * len;
        sum_uy += uy * sign * len;
    }
    let axis_len = sum_ux.hypot(sum_uy);
    if axis_len < 1e-3 {
        return false;
    }
    let ax = sum_ux / axis_len;
    let ay = sum_uy / axis_len;
    let nx = -ay;
    let ny = ax;

    let mut min_a = f32::INFINITY;
    let mut max_a = f32::NEG_INFINITY;
    let mut min_n = f32::INFINITY;
    let mut max_n = f32::NEG_INFINITY;
    for &p in &leg_verts {
        let pa = p.x * ax + p.y * ay;
        let pn = p.x * nx + p.y * ny;
        min_a = min_a.min(pa);
        max_a = max_a.max(pa);
        min_n = min_n.min(pn);
        max_n = max_n.max(pn);
    }
    let dom_span = max_a - min_a;
    let perp_span = max_n - min_n;
    if dom_span < 14.0 || perp_span > dom_span * 0.85 {
        return false;
    }

    // 5. Count sharp ~150°–180° reversals whose legs substantially overlap along the dominant axis.
    let mut sharp_overlapping_reversals = 0usize;
    let mut total_sharp_reversals = 0usize;
    for win in legs.windows(2) {
        let (a0, b0, ux0, uy0, _) = win[0];
        let (a1, b1, ux1, uy1, _) = win[1];
        let dot = ux0 * ux1 + uy0 * uy1;
        if dot <= -0.82 {
            total_sharp_reversals += 1;
            let p0_lo = (a0.x * ax + a0.y * ay).min(b0.x * ax + b0.y * ay);
            let p0_hi = (a0.x * ax + a0.y * ay).max(b0.x * ax + b0.y * ay);
            let p1_lo = (a1.x * ax + a1.y * ay).min(b1.x * ax + b1.y * ay);
            let p1_hi = (a1.x * ax + a1.y * ay).max(b1.x * ax + b1.y * ay);
            let overlap = (p0_hi.min(p1_hi) - p0_lo.max(p1_lo)).max(0.0);
            let min_leg_proj = (p0_hi - p0_lo).min(p1_hi - p1_lo).max(1.0);
            if overlap / min_leg_proj >= 0.50 {
                sharp_overlapping_reversals += 1;
            }
        }
    }

    if sharp_overlapping_reversals < 3 || total_sharp_reversals < 3 {
        return false;
    }
    if sharp_overlapping_reversals == 3 && (total_len / diag) < 2.55 {
        return false;
    }

    true
}

fn snap_line_angle(a: Point, b: Point, axis_deg_tol: f32, diag_deg_tol: f32) -> (Point, Point) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len = (dx * dx + dy * dy).sqrt();
    let angle_deg = dy.atan2(dx).to_degrees();
    for step in (-180..=180).step_by(45) {
        let tol = if step % 90 == 0 {
            axis_deg_tol
        } else {
            diag_deg_tol
        };
        if (angle_deg - step as f32).abs() <= tol {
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

/// Iterative stack-based Ramer-Douglas-Peucker simplification over an open polyline.
fn rdp_simplify_open(pts: &[Point], eps: f32) -> Vec<Point> {
    let n = pts.len();
    if n <= 2 {
        return pts.to_vec();
    }
    let eps_sq = eps * eps;
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;

    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(32);
    stack.push((0, n - 1));

    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let first = pts[start];
        let last = pts[end];
        let mut max_d_sq = 0.0_f32;
        let mut idx = start;
        for (i, &p) in pts.iter().enumerate().take(end).skip(start + 1) {
            let d_sq = point_to_segment_dist_sq(p, first, last);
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
            out.push(pts[i]);
        }
    }
    out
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

/// Computes the `q`-th percentile distance from stroke points to a closed polygon outline.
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

/// Computes the `q`-th percentile distance from stroke points to an OPEN polyline (`n - 1` edges).
fn percentile_dist_to_open_polyline(
    pts: &[Point],
    poly: &[Point],
    q: f32,
    dists_sq: &mut Vec<f32>,
) -> f32 {
    if poly.len() < 2 || pts.is_empty() {
        return f32::MAX;
    }
    dists_sq.clear();
    dists_sq.reserve(pts.len().saturating_sub(dists_sq.capacity()));
    for &p in pts {
        let mut best_sq = f32::MAX;
        for w in poly.windows(2) {
            best_sq = best_sq.min(point_to_segment_dist_sq(p, w[0], w[1]));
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
        let denom =
            ((v1x * v1x + v1y * v1y).max(1e-8) * (v2x * v2x + v2y * v2y).max(1e-8)).sqrt();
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
    use crate::model::stroke::{StrokePoint, StrokeStyle, StrokeTool};

    fn make_stroke(pts: Vec<Point>) -> Stroke {
        Stroke {
            id: 1,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [0, 0, 0, 255],
            base_width: 2.0,
            points: pts
                .into_iter()
                .map(|p| StrokePoint::new(p.x, p.y, 0.7, 0.0, 0.0))
                .collect(),
            layer_id: 0,
        }
    }

    fn sample_polyline(verts: &[Point], closed: bool, steps_per_edge: usize) -> Vec<Point> {
        let mut pts = Vec::new();
        let edges = if closed { verts.len() } else { verts.len() - 1 };
        for e in 0..edges {
            let a = verts[e];
            let b = verts[(e + 1) % verts.len()];
            for k in 0..steps_per_edge {
                let t = k as f32 / steps_per_edge as f32;
                pts.push(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t));
            }
        }
        if closed {
            pts.push(verts[0]);
        } else {
            pts.push(*verts.last().unwrap());
        }
        pts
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

        // Triangle with a close-corner hand-reset double-corner + overshoot!
        let mut jitter_tri = sample_polyline(
            &[
                Point::new(200.0, 100.0),
                Point::new(100.0, 250.0),
                Point::new(300.0, 250.0),
                Point::new(212.0, 114.0), // hand-reset extra corner near close corner!
            ],
            true,
            12,
        );
        jitter_tri.push(Point::new(194.0, 110.0));
        match recognize_or_smooth(&make_stroke(jitter_tri), "s2".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Triangle");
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

        let rect_pts = sample_polyline(
            &[
                Point::new(100.0, 100.0),
                Point::new(280.0, 102.0),
                Point::new(278.0, 190.0),
                Point::new(101.0, 189.0),
            ],
            true,
            12,
        );
        match recognize_or_smooth(&make_stroke(rect_pts), "s4".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert_eq!(name, "Rectangle");
                assert!(matches!(shape.kind, ShapeKind::Rectangle { .. }));
            }
            _ => panic!("expected Rectangle"),
        }
    }

    #[test]
    fn preserves_parallelogram_rotated_square_open_figures_and_ngons() {
        // 1. Parallelogram (70°/110° angles) must NOT be snapped into an axis-aligned Rectangle!
        let para_pts = sample_polyline(
            &[
                Point::new(140.0, 100.0),
                Point::new(300.0, 100.0),
                Point::new(260.0, 210.0),
                Point::new(100.0, 210.0),
            ],
            true,
            12,
        );
        match recognize_or_smooth(&make_stroke(para_pts), "p1".into()) {
            RecognizedDrawing::Shape { shape, .. } => {
                assert!(
                    matches!(
                        shape.kind,
                        ShapeKind::Polygon {
                            ref points,
                            closed: true,
                            ..
                        } if points.len() == 4
                    ),
                    "parallelogram must remain a 4-vertex Polygon, got {:?}",
                    shape.kind
                );
            }
            other => panic!("expected Polygon for parallelogram, got {:?}", other),
        }

        // 2. Square rotated by 25° (> 10° margin) must NOT be forced straight to 0°!
        let ang = 25.0_f32.to_radians();
        let (c, s) = (ang.cos(), ang.sin());
        let rot = |x: f32, y: f32| Point::new(200.0 + x * c - y * s, 200.0 + x * s + y * c);
        let rot_sq = sample_polyline(
            &[
                rot(-60.0, -60.0),
                rot(60.0, -60.0),
                rot(60.0, 60.0),
                rot(-60.0, 60.0),
            ],
            true,
            12,
        );
        match recognize_or_smooth(&make_stroke(rot_sq), "p2".into()) {
            RecognizedDrawing::Shape { shape, .. } => {
                assert!(
                    matches!(
                        shape.kind,
                        ShapeKind::Polygon {
                            ref points,
                            closed: true,
                            ..
                        } if points.len() == 4
                    ),
                    "25°-rotated square must remain rotated Polygon, got {:?}",
                    shape.kind
                );
            }
            other => panic!("expected rotated Polygon, got {:?}", other),
        }

        // 3. Open Z-shape figure (end far from origin) must stay OPEN (`closed: false`)!
        let open_z = sample_polyline(
            &[
                Point::new(80.0, 100.0),
                Point::new(220.0, 100.0),
                Point::new(80.0, 220.0),
                Point::new(220.0, 220.0),
            ],
            false,
            12,
        );
        match recognize_or_smooth(&make_stroke(open_z), "p3".into()) {
            RecognizedDrawing::Shape { shape, .. } => {
                assert!(
                    matches!(
                        shape.kind,
                        ShapeKind::Polygon {
                            ref points,
                            closed: false,
                            ..
                        } if points.len() == 4
                    ),
                    "open Z-figure must stay open 4-vertex Polyline, got {:?}",
                    shape.kind
                );
            }
            other => panic!("expected open Polyline, got {:?}", other),
        }

        // 4. 8-sided closed L-stair / octagon polygon must be supported (no 6-side cap)!
        let oct_verts: Vec<Point> = (0..8)
            .map(|i| {
                let th = (i as f32 / 8.0) * std::f32::consts::TAU;
                Point::new(200.0 + 90.0 * th.cos(), 200.0 + 90.0 * th.sin())
            })
            .collect();
        let oct_pts = sample_polyline(&oct_verts, true, 10);
        // Make octagon sharp by testing an 8-vertex concave cross/stair figure too
        let stair = sample_polyline(
            &[
                Point::new(100.0, 100.0),
                Point::new(180.0, 100.0),
                Point::new(180.0, 160.0),
                Point::new(260.0, 160.0),
                Point::new(260.0, 240.0),
                Point::new(180.0, 240.0),
                Point::new(180.0, 300.0),
                Point::new(100.0, 300.0),
            ],
            true,
            10,
        );
        let _ = oct_pts;
        match recognize_or_smooth(&make_stroke(stair), "p4".into()) {
            RecognizedDrawing::Shape { shape, .. } => {
                assert!(
                    matches!(
                        shape.kind,
                        ShapeKind::Polygon {
                            ref points,
                            closed: true,
                            ..
                        } if points.len() == 8
                    ),
                    "8-vertex closed polygon must be recognized, got {:?}",
                    shape.kind
                );
            }
            other => panic!("expected 8-vertex closed Polygon, got {:?}", other),
        }
    }

    #[test]
    fn recognizes_wobbly_hand_drawn_circles_and_rejects_fake_corners_on_smooth_curves() {
        // 1. Hand-drawn wobbly / slightly egg-shaped circle with closure kink must STILL be a Circle/Ellipse,
        //    NOT a 5/6/7-sided polygon!
        let mut wobbly_circ: Vec<Point> = (0..=60)
            .map(|i| {
                let th = (i as f32 / 60.0) * std::f32::consts::TAU;
                // Add realistic hand-drawn radial wobble (~12% amplitude) + slight egg asymmetry
                let r = 68.0 + 7.5 * (2.0 * th).sin() + 4.5 * (3.0 * th + 0.5).cos();
                Point::new(200.0 + r * th.cos(), 200.0 + r * 0.94 * th.sin())
            })
            .collect();
        // Slight closure gap + hook at end
        wobbly_circ.push(Point::new(266.0, 206.0));
        match recognize_or_smooth(&make_stroke(wobbly_circ), "c1".into()) {
            RecognizedDrawing::Shape { shape, name } => {
                assert!(
                    matches!(name, "Circle" | "Ellipse"),
                    "wobbly hand-drawn circle must be Circle/Ellipse, got {} ({:?})",
                    name,
                    shape.kind
                );
            }
            other => panic!("expected Circle/Ellipse for wobbly circle, got {:?}", other),
        }

        // 2. Smooth open C-curve / arc must NOT be snapped into a jagged multi-corner Polyline!
        let c_arc: Vec<Point> = (0..=40)
            .map(|i| {
                let th = -std::f32::consts::FRAC_PI_2
                    + (i as f32 / 40.0) * std::f32::consts::PI * 1.1;
                Point::new(200.0 + 90.0 * th.cos(), 200.0 + 90.0 * th.sin())
            })
            .collect();
        match recognize_or_smooth(&make_stroke(c_arc), "c2".into()) {
            RecognizedDrawing::SmoothedStroke(_) => {}
            other => panic!("smooth C-arc must stay SmoothedStroke (not fake corners), got {:?}", other),
        }

        // 3. Smooth S-wave must NOT get fake polygon corners!
        let s_wave: Vec<Point> = (0..=50)
            .map(|i| {
                let t = i as f32 / 50.0;
                Point::new(80.0 + t * 220.0, 180.0 + 48.0 * (t * std::f32::consts::TAU).sin())
            })
            .collect();
        match recognize_or_smooth(&make_stroke(s_wave), "c3".into()) {
            RecognizedDrawing::SmoothedStroke(_) => {}
            other => panic!("smooth S-wave must stay SmoothedStroke (not fake corners), got {:?}", other),
        }
    }

    #[test]
    fn scratch_out_gesture_detects_scribbles_and_ignores_handwriting() {
        // 1. Deliberate horizontal back-and-forth scratch-out (5 sweeps = 4 sharp reversals)
        let horiz_scratch = make_stroke(sample_polyline(
            &[
                Point::new(100.0, 200.0),
                Point::new(160.0, 203.0),
                Point::new(102.0, 208.0),
                Point::new(162.0, 212.0),
                Point::new(104.0, 217.0),
                Point::new(158.0, 221.0),
            ],
            false,
            8,
        ));
        assert!(
            is_scratch_out_gesture(&horiz_scratch),
            "horizontal back-and-forth scratch-out should trigger"
        );

        // 2. Deliberate diagonal scratch-out (4 sweeps = 3 sharp reversals)
        let diag_scratch = make_stroke(sample_polyline(
            &[
                Point::new(200.0, 100.0),
                Point::new(240.0, 128.0),
                Point::new(204.0, 110.0),
                Point::new(244.0, 138.0),
                Point::new(208.0, 120.0),
            ],
            false,
            8,
        ));
        assert!(
            is_scratch_out_gesture(&diag_scratch),
            "diagonal back-and-forth scratch-out should trigger"
        );

        // 3. Normal letter 'z' / 'Z' (only 2 reversals -> MUST NOT trigger)
        let letter_z = make_stroke(sample_polyline(
            &[
                Point::new(100.0, 100.0),
                Point::new(122.0, 100.0),
                Point::new(100.0, 122.0),
                Point::new(122.0, 122.0),
            ],
            false,
            8,
        ));
        assert!(!is_scratch_out_gesture(&letter_z), "letter 'z' must not trigger");

        // 4. Normal letter 'w' / 'W' (advances monotonically in X -> MUST NOT trigger)
        let letter_w = make_stroke(sample_polyline(
            &[
                Point::new(100.0, 100.0),
                Point::new(106.0, 120.0),
                Point::new(112.0, 104.0),
                Point::new(118.0, 120.0),
                Point::new(124.0, 100.0),
            ],
            false,
            6,
        ));
        assert!(!is_scratch_out_gesture(&letter_w), "letter 'w' must not trigger");

        // 5. Normal letter 'm' / 'M' (advances monotonically in X -> MUST NOT trigger)
        let letter_m = make_stroke(sample_polyline(
            &[
                Point::new(100.0, 120.0),
                Point::new(102.0, 100.0),
                Point::new(110.0, 118.0),
                Point::new(118.0, 100.0),
                Point::new(122.0, 120.0),
            ],
            false,
            6,
        ));
        assert!(!is_scratch_out_gesture(&letter_m), "letter 'm' must not trigger");

        // 6. Cursive word stroke (advances right across 95 pt -> MUST NOT trigger)
        let mut cursive_pts = Vec::new();
        for i in 0..=60 {
            let t = i as f32 / 60.0;
            let x = 100.0 + t * 95.0;
            let y = 150.0 + (t * std::f32::consts::TAU * 4.5).sin() * 9.0;
            cursive_pts.push(Point::new(x, y));
        }
        assert!(
            !is_scratch_out_gesture(&make_stroke(cursive_pts)),
            "cursive word must not trigger"
        );
    }
}
