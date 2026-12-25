use serde::{Deserialize, Serialize};

use crate::model::geometry::{Point, Rect};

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
    /// If true, this shape was proposed by an AI agent via MCP and MUST NOT be baked into
    /// exported PDFs until accepted by the user.
    #[serde(default)]
    pub proposed: bool,
    #[serde(default)]
    pub rationale: Option<String>,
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
            proposed: false,
            rationale: None,
        }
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

fn point_in_polygon(p: Point, poly: &[Point]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let pi = poly[i];
        let pj = poly[j];
        if ((pi.y > p.y) != (pj.y > p.y))
            && (p.x < (pj.x - pi.x) * (p.y - pi.y) / (pj.y - pi.y + 1e-6) + pi.x)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}
