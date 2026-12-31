use serde::{Deserialize, Serialize};

use crate::model::geometry::{point_in_polygon, polygon_bbox, Point, Rect};
use crate::model::stroke::StrokeStyle;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShapeKind {
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Arrow {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        /// Optional source node shape ID (for mind-maps / connected diagrams).
        #[serde(default)]
        from_id: Option<String>,
        /// Optional destination node shape ID (for mind-maps / connected diagrams).
        #[serde(default)]
        to_id: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    Rectangle {
        rect: Rect,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        fill: Option<[u8; 4]>,
        #[serde(default)]
        rounded: bool,
    },
    Ellipse {
        rect: Rect,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        fill: Option<[u8; 4]>,
    },
    CoordinateAxes {
        rect: Rect,
        x_min: f32,
        x_max: f32,
        y_min: f32,
        y_max: f32,
        grid_step: f32,
        #[serde(default)]
        x_label: Option<String>,
        #[serde(default)]
        y_label: Option<String>,
    },
    Highlight {
        rect: Rect,
    },
    Polygon {
        points: Vec<Point>,
        #[serde(default = "default_true")]
        closed: bool,
        #[serde(default)]
        fill: Option<[u8; 4]>,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shape {
    pub id: String,
    pub page_index: usize,
    pub kind: ShapeKind,
    pub stroke_color: [u8; 4],
    pub stroke_width: f32,
    /// Outline style (`Solid`, `Dashed`, `Dotted`).
    #[serde(default)]
    pub stroke_style: StrokeStyle,
    /// If true, this shape was proposed by an AI agent via MCP and MUST NOT be baked into
    /// exported PDFs until accepted by the user.
    #[serde(default)]
    pub proposed: bool,
    #[serde(default)]
    pub rationale: Option<String>,
    /// Multi-layer annotation owner (`0` = default `"Main"` layer).
    #[serde(default)]
    pub layer_id: u32,
}

impl Shape {
    pub fn bounding_box(&self) -> Rect {
        match &self.kind {
            ShapeKind::Line { x1, y1, x2, y2 }
            | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                Rect::from_points(Point::new(*x1, *y1), Point::new(*x2, *y2))
            }
            ShapeKind::Rectangle { rect, .. }
            | ShapeKind::Ellipse { rect, .. }
            | ShapeKind::CoordinateAxes { rect, .. }
            | ShapeKind::Highlight { rect } => *rect,
            ShapeKind::Polygon { points, .. } => {
                if let Some(first) = points.first() {
                    let mut min_x = first.x;
                    let mut max_x = first.x;
                    let mut min_y = first.y;
                    let mut max_y = first.y;
                    for p in &points[1..] {
                        min_x = min_x.min(p.x);
                        max_x = max_x.max(p.x);
                        min_y = min_y.min(p.y);
                        max_y = max_y.max(p.y);
                    }
                    Rect::from_ltrb(min_x, min_y, max_x, max_y)
                } else {
                    Rect::default()
                }
            }
        }
    }

    pub fn translate(&mut self, dx: f32, dy: f32) {
        match &mut self.kind {
            ShapeKind::Line { x1, y1, x2, y2 }
            | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                *x1 += dx;
                *y1 += dy;
                *x2 += dx;
                *y2 += dy;
            }
            ShapeKind::Rectangle { rect, .. }
            | ShapeKind::Ellipse { rect, .. }
            | ShapeKind::CoordinateAxes { rect, .. }
            | ShapeKind::Highlight { rect } => {
                *rect = rect.translate(dx, dy);
            }
            ShapeKind::Polygon { points, .. } => {
                for p in points {
                    p.x += dx;
                    p.y += dy;
                }
            }
        }
    }

    pub fn scale_about(&mut self, origin: Point, sx: f32, sy: f32) {
        let scale_pt = |p: Point| {
            Point::new(
                origin.x + (p.x - origin.x) * sx,
                origin.y + (p.y - origin.y) * sy,
            )
        };
        let scale_rect = |r: Rect| {
            let p0 = scale_pt(Point::new(r.x, r.y));
            let p1 = scale_pt(Point::new(r.right(), r.bottom()));
            Rect::from_points(p0, p1)
        };
        match &mut self.kind {
            ShapeKind::Line { x1, y1, x2, y2 } | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                let p1 = scale_pt(Point::new(*x1, *y1));
                let p2 = scale_pt(Point::new(*x2, *y2));
                *x1 = p1.x;
                *y1 = p1.y;
                *x2 = p2.x;
                *y2 = p2.y;
            }
            ShapeKind::Rectangle { rect, .. }
            | ShapeKind::Ellipse { rect, .. }
            | ShapeKind::CoordinateAxes { rect, .. }
            | ShapeKind::Highlight { rect } => {
                *rect = scale_rect(*rect);
            }
            ShapeKind::Polygon { points, .. } => {
                for p in points {
                    *p = scale_pt(*p);
                }
            }
        }
    }

    pub fn rotate_about(&mut self, center: Point, angle_rad: f32) {
        let (sin_a, cos_a) = angle_rad.sin_cos();
        let rot = |p: Point| -> Point {
            let dx = p.x - center.x;
            let dy = p.y - center.y;
            Point::new(
                center.x + dx * cos_a - dy * sin_a,
                center.y + dx * sin_a + dy * cos_a,
            )
        };
        let deg_mod90 = (angle_rad.to_degrees().rem_euclid(90.0)).min(90.0 - angle_rad.to_degrees().rem_euclid(90.0));
        match &mut self.kind {
            ShapeKind::Line { x1, y1, x2, y2 } | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                let p1 = rot(Point::new(*x1, *y1));
                let p2 = rot(Point::new(*x2, *y2));
                *x1 = p1.x;
                *y1 = p1.y;
                *x2 = p2.x;
                *y2 = p2.y;
            }
            ShapeKind::Polygon { points, .. } => {
                for p in points {
                    *p = rot(*p);
                }
            }
            ShapeKind::Rectangle { rect, fill, .. } => {
                let c0 = rot(Point::new(rect.x, rect.y));
                let c1 = rot(Point::new(rect.right(), rect.y));
                let c2 = rot(Point::new(rect.right(), rect.bottom()));
                let c3 = rot(Point::new(rect.x, rect.bottom()));
                if deg_mod90 < 0.5 {
                    let min_x = c0.x.min(c1.x).min(c2.x).min(c3.x);
                    let max_x = c0.x.max(c1.x).max(c2.x).max(c3.x);
                    let min_y = c0.y.min(c1.y).min(c2.y).min(c3.y);
                    let max_y = c0.y.max(c1.y).max(c2.y).max(c3.y);
                    *rect = Rect::from_ltrb(min_x, min_y, max_x, max_y);
                } else {
                    let f = *fill;
                    self.kind = ShapeKind::Polygon {
                        points: vec![c0, c1, c2, c3],
                        closed: true,
                        fill: f,
                    };
                }
            }
            ShapeKind::Ellipse { rect, fill, .. } => {
                let rx = rect.w * 0.5;
                let ry = rect.h * 0.5;
                if (rx - ry).abs() < 1.0 || deg_mod90 < 0.5 {
                    let new_c = rot(rect.center());
                    let is_90 = (angle_rad.to_degrees().rem_euclid(180.0) - 90.0).abs() < 1.0;
                    let (nw, nh) = if is_90 { (rect.h, rect.w) } else { (rect.w, rect.h) };
                    *rect = Rect::new(new_c.x - nw * 0.5, new_c.y - nh * 0.5, nw, nh);
                } else {
                    let ec = rect.center();
                    let pts: Vec<Point> = (0..32)
                        .map(|i| {
                            let t = (i as f32) * std::f32::consts::TAU / 32.0;
                            rot(Point::new(ec.x + rx * t.cos(), ec.y + ry * t.sin()))
                        })
                        .collect();
                    let f = *fill;
                    self.kind = ShapeKind::Polygon {
                        points: pts,
                        closed: true,
                        fill: f,
                    };
                }
            }
            ShapeKind::CoordinateAxes { rect, .. } | ShapeKind::Highlight { rect } => {
                let new_c = rot(rect.center());
                *rect = Rect::new(new_c.x - rect.w * 0.5, new_c.y - rect.h * 0.5, rect.w, rect.h);
            }
        }
    }

    pub fn flip_h(&mut self, cx: f32) {
        let fx = |x: f32| 2.0 * cx - x;
        match &mut self.kind {
            ShapeKind::Line { x1, x2, .. } | ShapeKind::Arrow { x1, x2, .. } => {
                *x1 = fx(*x1);
                *x2 = fx(*x2);
            }
            ShapeKind::Rectangle { rect, .. }
            | ShapeKind::Ellipse { rect, .. }
            | ShapeKind::CoordinateAxes { rect, .. }
            | ShapeKind::Highlight { rect } => {
                rect.x = fx(rect.right());
            }
            ShapeKind::Polygon { points, .. } => {
                for p in points {
                    p.x = fx(p.x);
                }
            }
        }
    }

    pub fn flip_v(&mut self, cy: f32) {
        let fy = |y: f32| 2.0 * cy - y;
        match &mut self.kind {
            ShapeKind::Line { y1, y2, .. } | ShapeKind::Arrow { y1, y2, .. } => {
                *y1 = fy(*y1);
                *y2 = fy(*y2);
            }
            ShapeKind::Rectangle { rect, .. }
            | ShapeKind::Ellipse { rect, .. }
            | ShapeKind::CoordinateAxes { rect, .. }
            | ShapeKind::Highlight { rect } => {
                rect.y = fy(rect.bottom());
            }
            ShapeKind::Polygon { points, .. } => {
                for p in points {
                    p.y = fy(p.y);
                }
            }
        }
    }

    /// Returns true if this shape currently has a fill color enabled.
    pub fn is_filled(&self) -> bool {
        match &self.kind {
            ShapeKind::Rectangle { fill, .. }
            | ShapeKind::Ellipse { fill, .. }
            | ShapeKind::Polygon { fill, .. } => fill.is_some(),
            _ => false,
        }
    }

    /// Enables or disables translucent fill (derived from `self.stroke_color`) on fillable shapes.
    pub fn set_fill_enabled(&mut self, filled: bool) {
        let fill_val = if filled {
            Some([
                self.stroke_color[0],
                self.stroke_color[1],
                self.stroke_color[2],
                64,
            ])
        } else {
            None
        };
        match &mut self.kind {
            ShapeKind::Rectangle { fill, .. }
            | ShapeKind::Ellipse { fill, .. }
            | ShapeKind::Polygon { fill, closed: true, .. } => {
                *fill = fill_val;
            }
            _ => {}
        }
    }

    /// Updates `stroke_color` (and keeps any active fill color synced to the new RGB).
    pub fn set_color(&mut self, color: [u8; 4]) {
        self.stroke_color = color;
        match &mut self.kind {
            ShapeKind::Rectangle { fill: Some(fc), .. }
            | ShapeKind::Ellipse { fill: Some(fc), .. }
            | ShapeKind::Polygon { fill: Some(fc), .. } => {
                *fc = [color[0], color[1], color[2], fc[3]];
            }
            _ => {}
        }
    }

    /// Returns `true` if this shape matches a freeform lasso polygon (center or bbox/endpoints inside).
    pub fn matches_lasso(&self, poly: &[Point]) -> bool {
        let Some(poly_bb) = polygon_bbox(poly) else {
            return false;
        };
        let bb = self.bounding_box();
        if !bb.intersects(&poly_bb) {
            return false;
        }
        if point_in_polygon(bb.center(), poly) {
            return true;
        }
        match &self.kind {
            ShapeKind::Line { x1, y1, x2, y2 } | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                let mid = Point::new((*x1 + *x2) * 0.5, (*y1 + *y2) * 0.5);
                point_in_polygon(mid, poly)
                    || (point_in_polygon(Point::new(*x1, *y1), poly)
                        && point_in_polygon(Point::new(*x2, *y2), poly))
            }
            ShapeKind::Polygon { points, .. } if !points.is_empty() => {
                let inside = points.iter().filter(|&&p| point_in_polygon(p, poly)).count();
                inside * 2 >= points.len()
            }
            _ => {
                let corners = [
                    Point::new(bb.x, bb.y),
                    Point::new(bb.right(), bb.y),
                    Point::new(bb.right(), bb.bottom()),
                    Point::new(bb.x, bb.bottom()),
                ];
                corners.iter().filter(|&&c| point_in_polygon(c, poly)).count() >= 3
            }
        }
    }

    /// Fraction of the shape contained inside `sel` (0.0..=1.0).
    /// Spec invariant: drag-selection moves shapes only when >= 90% lies inside `sel`.
    pub fn containment_in(&self, sel: &Rect) -> f32 {
        match &self.kind {
            ShapeKind::Line { x1, y1, x2, y2 }
            | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                let min_x = x1.min(*x2);
                let max_x = x1.max(*x2);
                let min_y = y1.min(*y2);
                let max_y = y1.max(*y2);
                let sel_r = sel.right();
                let sel_b = sel.bottom();
                if max_x < sel.x || min_x > sel_r || max_y < sel.y || min_y > sel_b {
                    return 0.0;
                }
                if min_x >= sel.x && max_x <= sel_r && min_y >= sel.y && max_y <= sel_b {
                    return 1.0;
                }
                let dx = *x2 - *x1;
                let dy = *y2 - *y1;
                if dx * dx + dy * dy < 1e-8 {
                    return if sel.contains_point(Point::new(*x1, *y1)) {
                        1.0
                    } else {
                        0.0
                    };
                }
                const SAMPLES: u32 = 20;
                let mut hits = 0_u32;
                for i in 0..SAMPLES {
                    let t = (i as f32 + 0.5) * (1.0 / SAMPLES as f32);
                    let px = *x1 + dx * t;
                    let py = *y1 + dy * t;
                    if px >= sel.x && px <= sel_r && py >= sel.y && py <= sel_b {
                        hits += 1;
                    }
                }
                hits as f32 * (1.0 / SAMPLES as f32)
            }
            _ => self.bounding_box().containment_in(sel),
        }
    }

    /// Returns `[min_x, min_y, max_x, max_y]` inflated by `stroke_width * 0.5` for fast O(1) eraser culling.
    #[inline]
    pub(crate) fn eraser_cull_ltrb(&self) -> [f32; 4] {
        let bbox = self.bounding_box();
        let hw = self.stroke_width * 0.5;
        [bbox.x - hw, bbox.y - hw, bbox.right() + hw, bbox.bottom() + hw]
    }

    /// Returns `true` if an eraser circle `(center, radius)` touches/intersects this shape.
    /// Used so the eraser fully erases geometric shapes while still partially erasing freehand strokes.
    pub fn intersects_circle(&self, center: Point, radius: f32) -> bool {
        let pad_r = radius + self.stroke_width * 0.5;
        let bbox = self.bounding_box();
        let eraser_bbox = Rect::new(
            center.x - pad_r,
            center.y - pad_r,
            pad_r * 2.0,
            pad_r * 2.0,
        );
        if !bbox.intersects(&eraser_bbox) {
            return false;
        }
        let pad_r2 = pad_r * pad_r;
        match &self.kind {
            ShapeKind::Line { x1, y1, x2, y2 } | ShapeKind::Arrow { x1, y1, x2, y2, .. } => {
                point_seg_dist_sq(center, Point::new(*x1, *y1), Point::new(*x2, *y2)) <= pad_r2
            }
            ShapeKind::Rectangle { rect, fill, .. } => {
                if fill.is_some() && rect.contains_point(center) {
                    return true;
                }
                let tl = Point::new(rect.x, rect.y);
                let tr = Point::new(rect.right(), rect.y);
                let br = Point::new(rect.right(), rect.bottom());
                let bl = Point::new(rect.x, rect.bottom());
                point_seg_dist_sq(center, tl, tr) <= pad_r2
                    || point_seg_dist_sq(center, tr, br) <= pad_r2
                    || point_seg_dist_sq(center, br, bl) <= pad_r2
                    || point_seg_dist_sq(center, bl, tl) <= pad_r2
            }
            ShapeKind::Ellipse { rect, fill, .. } => {
                let cx = rect.x + rect.w * 0.5;
                let cy = rect.y + rect.h * 0.5;
                let rx = (rect.w * 0.5).max(1.0);
                let ry = (rect.h * 0.5).max(1.0);
                let nx = (center.x - cx) / (rx + pad_r);
                let ny = (center.y - cy) / (ry + pad_r);
                if nx * nx + ny * ny > 1.0 {
                    return false;
                }
                if fill.is_some() {
                    return true;
                }
                let irx = (rx - pad_r).max(0.0);
                let iry = (ry - pad_r).max(0.0);
                if irx <= 1.0 || iry <= 1.0 {
                    return true;
                }
                let inx = (center.x - cx) / irx;
                let iny = (center.y - cy) / iry;
                inx * inx + iny * iny >= 1.0
            }
            ShapeKind::Polygon {
                points,
                closed,
                fill,
            } => {
                if points.is_empty() {
                    return false;
                }
                if points.len() == 1 {
                    let dx = center.x - points[0].x;
                    let dy = center.y - points[0].y;
                    return dx * dx + dy * dy <= pad_r2;
                }
                for win in points.windows(2) {
                    if point_seg_dist_sq(center, win[0], win[1]) <= pad_r2 {
                        return true;
                    }
                }
                if *closed && points.len() >= 3 {
                    if point_seg_dist_sq(center, *points.last().unwrap(), points[0]) <= pad_r2 {
                        return true;
                    }
                    if fill.is_some() && point_in_polygon(center, points) {
                        return true;
                    }
                }
                false
            }
            ShapeKind::CoordinateAxes { rect, .. } | ShapeKind::Highlight { rect } => {
                rect.intersects(&eraser_bbox)
            }
        }
    }

    /// Computes attachment anchor point on the perimeter of a node shape facing `target`.
    pub fn anchor_toward(&self, target: Point) -> Point {
        let bbox = self.bounding_box();
        let c = bbox.center();
        let dx = target.x - c.x;
        let dy = target.y - c.y;
        if dx.abs() < 1e-4 && dy.abs() < 1e-4 {
            return c;
        }
        let hw = (bbox.w * 0.5).max(1.0);
        let hh = (bbox.h * 0.5).max(1.0);
        let scale = (dx.abs() / hw).max(dy.abs() / hh);
        Point::new(c.x + dx / scale, c.y + dy / scale)
    }

    /// Snap a dragged shape when Shift/hold snapping is active (horizontal/vertical/45° for lines,
    /// square/circle for rectangles/ellipses).
    pub fn snap_from_drag(
        id: String,
        page_index: usize,
        tool: QuickShapeTool,
        start: Point,
        end: Point,
        snap: bool,
        stroke_color: [u8; 4],
        stroke_width: f32,
    ) -> Self {
        let mut end = end;
        if snap {
            let dx = end.x - start.x;
            let dy = end.y - start.y;
            match tool {
                QuickShapeTool::Line | QuickShapeTool::Arrow => {
                    let angle = dy.atan2(dx);
                    let snapped = (angle / (std::f32::consts::FRAC_PI_4)).round()
                        * std::f32::consts::FRAC_PI_4;
                    let len = (dx * dx + dy * dy).sqrt();
                    end = Point::new(start.x + len * snapped.cos(), start.y + len * snapped.sin());
                }
                QuickShapeTool::Rectangle
                | QuickShapeTool::RoundedRect
                | QuickShapeTool::Ellipse
                | QuickShapeTool::Triangle
                | QuickShapeTool::RightTriangle
                | QuickShapeTool::Diamond
                | QuickShapeTool::Pentagon
                | QuickShapeTool::Hexagon
                | QuickShapeTool::Star
                | QuickShapeTool::CoordinateAxes => {
                    let side = dx.abs().max(dy.abs());
                    end = Point::new(
                        start.x + side * dx.signum(),
                        start.y + side * dy.signum(),
                    );
                }
            }
        }

        let kind = match tool {
            QuickShapeTool::Line => ShapeKind::Line {
                x1: start.x,
                y1: start.y,
                x2: end.x,
                y2: end.y,
            },
            QuickShapeTool::Arrow => ShapeKind::Arrow {
                x1: start.x,
                y1: start.y,
                x2: end.x,
                y2: end.y,
                from_id: None,
                to_id: None,
                label: None,
            },
            QuickShapeTool::Rectangle => ShapeKind::Rectangle {
                rect: Rect::from_points(start, end),
                label: None,
                fill: None,
                rounded: false,
            },
            QuickShapeTool::RoundedRect => ShapeKind::Rectangle {
                rect: Rect::from_points(start, end),
                label: None,
                fill: None,
                rounded: true,
            },
            QuickShapeTool::Ellipse => ShapeKind::Ellipse {
                rect: Rect::from_points(start, end),
                label: None,
                fill: None,
            },
            QuickShapeTool::Triangle => {
                let r = Rect::from_points(start, end);
                ShapeKind::Polygon {
                    points: vec![
                        Point::new(r.x + r.w * 0.5, r.y),
                        Point::new(r.right(), r.bottom()),
                        Point::new(r.x, r.bottom()),
                    ],
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::RightTriangle => {
                let r = Rect::from_points(start, end);
                ShapeKind::Polygon {
                    points: vec![
                        Point::new(r.x, r.y),
                        Point::new(r.right(), r.bottom()),
                        Point::new(r.x, r.bottom()),
                    ],
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::Diamond => {
                let r = Rect::from_points(start, end);
                ShapeKind::Polygon {
                    points: vec![
                        Point::new(r.x + r.w * 0.5, r.y),
                        Point::new(r.right(), r.y + r.h * 0.5),
                        Point::new(r.x + r.w * 0.5, r.bottom()),
                        Point::new(r.x, r.y + r.h * 0.5),
                    ],
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::Pentagon => {
                let r = Rect::from_points(start, end);
                let cx = r.x + r.w * 0.5;
                let cy = r.y + r.h * 0.52;
                let rx = r.w * 0.5;
                let ry = r.h * 0.5;
                let pts = (0..5)
                    .map(|i| {
                        let ang = -std::f32::consts::FRAC_PI_2
                            + (i as f32) * std::f32::consts::TAU / 5.0;
                        Point::new(cx + rx * ang.cos(), cy + ry * ang.sin())
                    })
                    .collect();
                ShapeKind::Polygon {
                    points: pts,
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::Hexagon => {
                let r = Rect::from_points(start, end);
                let cx = r.x + r.w * 0.5;
                let cy = r.y + r.h * 0.5;
                let rx = r.w * 0.5;
                let ry = r.h * 0.5;
                let pts = (0..6)
                    .map(|i| {
                        let ang = (i as f32) * std::f32::consts::TAU / 6.0;
                        Point::new(cx + rx * ang.cos(), cy + ry * ang.sin())
                    })
                    .collect();
                ShapeKind::Polygon {
                    points: pts,
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::Star => {
                let r = Rect::from_points(start, end);
                let cx = r.x + r.w * 0.5;
                let cy = r.y + r.h * 0.52;
                let rx = r.w * 0.5;
                let ry = r.h * 0.5;
                let pts = (0..10)
                    .map(|i| {
                        let ang = -std::f32::consts::FRAC_PI_2
                            + (i as f32) * std::f32::consts::TAU / 10.0;
                        let rad = if i % 2 == 0 { 1.0 } else { 0.42 };
                        Point::new(cx + rx * rad * ang.cos(), cy + ry * rad * ang.sin())
                    })
                    .collect();
                ShapeKind::Polygon {
                    points: pts,
                    closed: true,
                    fill: None,
                }
            }
            QuickShapeTool::CoordinateAxes => ShapeKind::CoordinateAxes {
                rect: Rect::from_points(start, end),
                x_min: -5.0,
                x_max: 5.0,
                y_min: -5.0,
                y_max: 5.0,
                grid_step: 1.0,
                x_label: Some("x".to_string()),
                y_label: Some("y".to_string()),
            },
        };

        Self {
            id,
            page_index,
            kind,
            stroke_color,
            stroke_width,
            stroke_style: StrokeStyle::Solid,
            proposed: false,
            rationale: None,
            layer_id: 0,
        }
    }

    /// Creates a snapped shape from a drag gesture with explicit `stroke_style` and optional `filled` flag.
    #[allow(clippy::too_many_arguments)]
    pub fn snap_from_drag_styled(
        id: String,
        page_index: usize,
        tool: QuickShapeTool,
        start: Point,
        end: Point,
        snap: bool,
        stroke_color: [u8; 4],
        stroke_width: f32,
        stroke_style: StrokeStyle,
        filled: bool,
    ) -> Self {
        let mut sh = Self::snap_from_drag(
            id,
            page_index,
            tool,
            start,
            end,
            snap,
            stroke_color,
            stroke_width,
        );
        sh.stroke_style = stroke_style.for_shape();
        if filled {
            sh.set_fill_enabled(true);
        }
        sh
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickShapeTool {
    Line,
    Arrow,
    Rectangle,
    RoundedRect,
    Ellipse,
    Triangle,
    RightTriangle,
    Diamond,
    Pentagon,
    Hexagon,
    Star,
    CoordinateAxes,
}

impl QuickShapeTool {
    pub const ALL: [Self; 12] = [
        Self::Line,
        Self::Arrow,
        Self::Rectangle,
        Self::RoundedRect,
        Self::Ellipse,
        Self::Triangle,
        Self::RightTriangle,
        Self::Diamond,
        Self::Pentagon,
        Self::Hexagon,
        Self::Star,
        Self::CoordinateAxes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Line => "Line",
            Self::Arrow => "Arrow",
            Self::Rectangle => "Rect",
            Self::RoundedRect => "Rounded",
            Self::Ellipse => "Circle",
            Self::Triangle => "Triangle",
            Self::RightTriangle => "Right Tri",
            Self::Diamond => "Diamond",
            Self::Pentagon => "Pentagon",
            Self::Hexagon => "Hexagon",
            Self::Star => "Star",
            Self::CoordinateAxes => "Axes",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Line => Self::Arrow,
            Self::Arrow => Self::Rectangle,
            Self::Rectangle => Self::RoundedRect,
            Self::RoundedRect => Self::Ellipse,
            Self::Ellipse => Self::Triangle,
            Self::Triangle => Self::RightTriangle,
            Self::RightTriangle => Self::Diamond,
            Self::Diamond => Self::Pentagon,
            Self::Pentagon => Self::Hexagon,
            Self::Hexagon => Self::Star,
            Self::Star => Self::CoordinateAxes,
            Self::CoordinateAxes => Self::Line,
        }
    }
}

#[inline]
fn point_seg_dist_sq(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let l2 = dx * dx + dy * dy;
    if l2 < 1e-6 {
        let px = p.x - a.x;
        let py = p.y - a.y;
        return px * px + py * py;
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0);
    let px = p.x - (a.x + t * dx);
    let py = p.y - (a.y + t * dy);
    px * px + py * py
}
