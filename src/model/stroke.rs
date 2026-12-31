use serde::{Deserialize, Serialize};

use crate::model::geometry::{point_in_polygon, polygon_bbox, Point, Rect};

/// Visual rendering & PDF export style for freehand strokes and geometric shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrokeStyle {
    #[default]
    Solid,
    Dashed,
    Dotted,
    Calligraphy,
}

impl StrokeStyle {
    pub const ALL: [Self; 4] = [Self::Solid, Self::Dashed, Self::Dotted, Self::Calligraphy];

    #[inline]
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Solid => 0,
            Self::Dashed => 1,
            Self::Dotted => 2,
            Self::Calligraphy => 3,
        }
    }

    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Dashed,
            2 => Self::Dotted,
            3 => Self::Calligraphy,
            _ => Self::Solid,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Dashed => "Dash",
            Self::Dotted => "Dot",
            Self::Calligraphy => "Callig",
        }
    }

    /// Shape outlines support `Solid`, `Dashed`, and `Dotted` (`Calligraphy` maps to `Solid`).
    #[inline]
    pub fn for_shape(self) -> Self {
        match self {
            Self::Calligraphy => Self::Solid,
            other => other,
        }
    }
}

/// Default linear cubic Bézier pressure curve control points `[x1, y1, x2, y2]`.
pub const PRESSURE_CURVE_LINEAR: [f32; 4] = [0.33, 0.33, 0.67, 0.67];
/// Soft pressure curve (reaches fuller width at lighter stylus pressure).
pub const PRESSURE_CURVE_SOFT: [f32; 4] = [0.15, 0.65, 0.45, 0.92];
/// Firm pressure curve (stays thin until firm stylus pressure is applied).
pub const PRESSURE_CURVE_FIRM: [f32; 4] = [0.55, 0.08, 0.85, 0.35];

/// Evaluates a cubic Bézier pressure curve from `(0, 0)` to `(1, 1)` with control points
/// `(curve[0], curve[1])` and `(curve[2], curve[3])` at input pressure `p` in `0.0..=1.0`.
#[inline]
pub fn eval_pressure_curve(p: f32, curve: [f32; 4]) -> f32 {
    let x = p.clamp(0.0, 1.0);
    let x1 = curve[0].clamp(0.0, 1.0);
    let y1 = curve[1].clamp(0.0, 1.0);
    let x2 = curve[2].clamp(0.0, 1.0);
    let y2 = curve[3].clamp(0.0, 1.0);
    if (x1 - y1).abs() < 1e-3 && (x2 - y2).abs() < 1e-3 {
        return x;
    }
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    // Solve Bx(t) = x via 5 Newton-Raphson steps with clamped bisection fallback.
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut t = x;
    for _ in 0..8 {
        let u = 1.0 - t;
        let bx = 3.0 * u * u * t * x1 + 3.0 * u * t * t * x2 + t * t * t;
        let err = bx - x;
        if err.abs() < 1e-4 {
            break;
        }
        if err < 0.0 {
            lo = t;
        } else {
            hi = t;
        }
        let dbx = 3.0 * u * u * x1 + 6.0 * u * t * (x2 - x1) + 3.0 * t * t * (1.0 - x2);
        let next = if dbx.abs() > 1e-4 {
            t - err / dbx
        } else {
            0.5 * (lo + hi)
        };
        t = if next > lo && next < hi {
            next
        } else {
            0.5 * (lo + hi)
        };
    }
    let u = 1.0 - t;
    let by = 3.0 * u * u * t * y1 + 3.0 * u * t * t * y2 + t * t * t;
    by.clamp(0.0, 1.0)
}

/// Computes effective stroke width from raw stylus pressure, `pressure_gamma`, and `pressure_curve`.
#[inline]
pub fn pressure_to_width(
    base_width: f32,
    raw_pressure: f32,
    pressure_gamma: f32,
    curve: [f32; 4],
) -> f32 {
    let curved = eval_pressure_curve(raw_pressure, curve);
    let p = curved.clamp(0.05, 1.0).powf(pressure_gamma.max(0.2));
    base_width * (0.25 + 1.35 * p)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrokeTool {
    Pen,
    Highlighter,
}

impl StrokeTool {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Pen => 0,
            Self::Highlighter => 1,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Pen),
            1 => Some(Self::Highlighter),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StrokePoint {
    pub x: f32,
    pub y: f32,
    /// Normalized stylus pressure in 0.0..=1.0 (mouse defaults to 0.5).
    pub pressure: f32,
    /// Stylus tilt in degrees (-90.0..=90.0).
    pub tilt_x: f32,
    pub tilt_y: f32,
}

impl StrokePoint {
    pub const fn new(x: f32, y: f32, pressure: f32, tilt_x: f32, tilt_y: f32) -> Self {
        Self {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
        }
    }

    pub const fn pos(self) -> Point {
        Point::new(self.x, self.y)
    }

    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self {
            x: self.x + (other.x - self.x) * t,
            y: self.y + (other.y - self.y) * t,
            pressure: self.pressure + (other.pressure - self.pressure) * t,
            tilt_x: self.tilt_x + (other.tilt_x - self.tilt_x) * t,
            tilt_y: self.tilt_y + (other.tilt_y - self.tilt_y) * t,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stroke {
    pub id: u64,
    pub page_index: usize,
    pub tool: StrokeTool,
    /// Visual style (`Solid`, `Dashed`, `Dotted`, `Calligraphy`).
    #[serde(default)]
    pub style: StrokeStyle,
    /// RGBA color bytes.
    pub color: [u8; 4],
    /// Base stroke width in PDF points.
    pub base_width: f32,
    pub points: Vec<StrokePoint>,
    /// Multi-layer annotation owner (`0` = default `"Main"` layer).
    #[serde(default)]
    pub layer_id: u32,
}

impl Stroke {
    #[inline]
    pub fn bounding_box(&self) -> Option<Rect> {
        let first = self.points.first()?;
        let mut min_x = first.x;
        let mut max_x = first.x;
        let mut min_y = first.y;
        let mut max_y = first.y;
        for p in &self.points[1..] {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let pad = self.base_width * 0.6;
        Some(Rect::from_ltrb(min_x - pad, min_y - pad, max_x + pad, max_y + pad))
    }

    /// Tight `[min_x, min_y, max_x, max_y]` bounding box (padded by `base_width * 0.6`), or
    /// `[+inf, +inf, -inf, -inf]` if empty so intersection tests fail branchlessly.
    #[inline]
    pub(crate) fn bounding_ltrb(&self) -> [f32; 4] {
        let Some(first) = self.points.first() else {
            return [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        };
        let mut min_x = first.x;
        let mut max_x = first.x;
        let mut min_y = first.y;
        let mut max_y = first.y;
        for p in &self.points[1..] {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let pad = self.base_width * 0.6;
        [min_x - pad, min_y - pad, max_x + pad, max_y + pad]
    }

    pub fn translate(&mut self, dx: f32, dy: f32) {
        for p in &mut self.points {
            p.x += dx;
            p.y += dy;
        }
    }

    pub fn scale_about(&mut self, origin: Point, sx: f32, sy: f32) {
        for p in &mut self.points {
            p.x = origin.x + (p.x - origin.x) * sx;
            p.y = origin.y + (p.y - origin.y) * sy;
        }
        let s_mean = (sx.abs() * sy.abs()).sqrt();
        if s_mean.is_finite() && s_mean > 0.05 {
            self.base_width = (self.base_width * s_mean).clamp(0.4, 48.0);
        }
    }

    pub fn rotate_about(&mut self, center: Point, angle_rad: f32) {
        let (sin_a, cos_a) = angle_rad.sin_cos();
        for p in &mut self.points {
            let dx = p.x - center.x;
            let dy = p.y - center.y;
            p.x = center.x + dx * cos_a - dy * sin_a;
            p.y = center.y + dx * sin_a + dy * cos_a;
        }
    }

    pub fn flip_h(&mut self, cx: f32) {
        for p in &mut self.points {
            p.x = 2.0 * cx - p.x;
        }
    }

    pub fn flip_v(&mut self, cy: f32) {
        for p in &mut self.points {
            p.y = 2.0 * cy - p.y;
        }
    }

    /// Fraction of stroke arc-length contained inside a freeform lasso polygon (0.0..=1.0).
    pub fn containment_in_polygon(&self, poly: &[Point]) -> f32 {
        let Some(&first) = self.points.first() else {
            return 0.0;
        };
        let Some(poly_bb) = polygon_bbox(poly) else {
            return 0.0;
        };
        if let Some(sb) = self.bounding_box() {
            if !sb.intersects(&poly_bb) {
                return 0.0;
            }
        }
        if self.points.len() == 1 {
            return if point_in_polygon(first.pos(), poly) {
                1.0
            } else {
                0.0
            };
        }
        let mut total_len = 0.0_f32;
        let mut inside_len = 0.0_f32;
        for win in self.points.windows(2) {
            let a = win[0];
            let b = win[1];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let len_sq = dx * dx + dy * dy;
            if len_sq <= 1e-10 {
                continue;
            }
            let seg_len = len_sq.sqrt();
            total_len += seg_len;
            let a_in = point_in_polygon(a.pos(), poly);
            let b_in = point_in_polygon(b.pos(), poly);
            if a_in && b_in {
                inside_len += seg_len;
            } else {
                const SAMPLES: u32 = 5;
                let mut hits = 0_u32;
                for i in 0..SAMPLES {
                    let t = (i as f32 + 0.5) * (1.0 / SAMPLES as f32);
                    if point_in_polygon(Point::new(a.x + dx * t, a.y + dy * t), poly) {
                        hits += 1;
                    }
                }
                inside_len += seg_len * (hits as f32 * (1.0 / SAMPLES as f32));
            }
        }
        if total_len <= 1e-5 {
            return if point_in_polygon(first.pos(), poly) {
                1.0
            } else {
                0.0
            };
        }
        (inside_len / total_len).clamp(0.0, 1.0)
    }

    /// Computes effective width at a given point (pressure-sensitive for Pen, flat for Highlighter).
    pub fn width_at(&self, pt: StrokePoint, pressure_gamma: f32) -> f32 {
        match self.tool {
            StrokeTool::Highlighter => self.base_width,
            StrokeTool::Pen => {
                let p = pt.pressure.clamp(0.05, 1.0).powf(pressure_gamma.max(0.2));
                self.base_width * (0.25 + 1.35 * p)
            }
        }
    }

    /// Fraction of stroke arc-length (or points if single-point) contained inside `sel` (0.0..=1.0).
    /// Spec invariant: drag-select only selects a stroke when >= 0.90 is inside the selection box.
    pub fn containment_in(&self, sel: &Rect) -> f32 {
        let Some(&first) = self.points.first() else {
            return 0.0;
        };
        if self.points.len() == 1 {
            return if sel.contains_point(first.pos()) {
                1.0
            } else {
                0.0
            };
        }

        // Fast unpadded point-bbox early-out (0.0 if disjoint, 1.0 if completely inside `sel`).
        let mut min_x = first.x;
        let mut max_x = first.x;
        let mut min_y = first.y;
        let mut max_y = first.y;
        for p in &self.points[1..] {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let sel_r = sel.right();
        let sel_b = sel.bottom();
        if max_x < sel.x || min_x > sel_r || max_y < sel.y || min_y > sel_b {
            return 0.0;
        }
        if min_x >= sel.x && max_x <= sel_r && min_y >= sel.y && max_y <= sel_b {
            return 1.0;
        }

        let mut total_len = 0.0_f32;
        let mut inside_len = 0.0_f32;
        for win in self.points.windows(2) {
            let a = win[0];
            let b = win[1];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let len_sq = dx * dx + dy * dy;
            if len_sq <= 1e-10 {
                continue;
            }
            let seg_len = len_sq.sqrt();
            total_len += seg_len;

            let a_in = a.x >= sel.x && a.x <= sel_r && a.y >= sel.y && a.y <= sel_b;
            let b_in = b.x >= sel.x && b.x <= sel_r && b.y >= sel.y && b.y <= sel_b;
            if a_in && b_in {
                inside_len += seg_len;
                continue;
            }
            if (a.x < sel.x && b.x < sel.x)
                || (a.x > sel_r && b.x > sel_r)
                || (a.y < sel.y && b.y < sel.y)
                || (a.y > sel_b && b.y > sel_b)
            {
                continue;
            }

            // Sample 5 midpoints along each crossing segment for fast accurate containment fraction
            let mut hits = 0_u32;
            const SAMPLES: u32 = 5;
            for i in 0..SAMPLES {
                let t = (i as f32 + 0.5) * (1.0 / SAMPLES as f32);
                let px = a.x + dx * t;
                let py = a.y + dy * t;
                if px >= sel.x && px <= sel_r && py >= sel.y && py <= sel_b {
                    hits += 1;
                }
            }
            inside_len += seg_len * (hits as f32 * (1.0 / SAMPLES as f32));
        }
        if total_len <= 1e-5 {
            return if sel.contains_point(first.pos()) {
                1.0
            } else {
                0.0
            };
        }
        (inside_len / total_len).clamp(0.0, 1.0)
    }

    /// Partial / segment eraser: removes ONLY the portion of this stroke inside the circle
    /// `(center, radius)`, splitting into 0, 1, or multiple surviving sub-strokes.
    /// Returns `None` if the eraser circle does not intersect the stroke at all.
    /// Returns `Some(fragments)` if modified (fragments may be empty if the entire stroke lay inside the eraser).
    pub fn erase_circle(
        &self,
        center: Point,
        radius: f32,
        next_id: &mut impl FnMut() -> u64,
    ) -> Option<Vec<Stroke>> {
        let bbox = self.bounding_ltrb();
        let ex0 = center.x - radius;
        let ey0 = center.y - radius;
        let ex1 = center.x + radius;
        let ey1 = center.y + radius;
        if !(bbox[0] < ex1 && bbox[2] > ex0 && bbox[1] < ey1 && bbox[3] > ey0) {
            return None;
        }
        let mut out = Vec::new();
        if self.erase_circle_into_unchecked(center, radius, next_id, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    /// Bbox-already-checked partial eraser that appends surviving fragments directly into `out`
    /// without allocating a temporary `Vec<Vec<StrokePoint>>` or a return `Vec<Stroke>`.
    /// Returns `true` if the stroke was modified/erased, `false` if untouched (0 allocations on miss).
    pub(crate) fn erase_circle_into_unchecked(
        &self,
        center: Point,
        radius: f32,
        next_id: &mut impl FnMut() -> u64,
        out: &mut Vec<Stroke>,
    ) -> bool {
        if self.points.is_empty() {
            return false;
        }

        let r2 = radius * radius;
        let ex0 = center.x - radius;
        let ey0 = center.y - radius;
        let ex1 = center.x + radius;
        let ey1 = center.y + radius;

        #[inline]
        fn is_inside(p: StrokePoint, center: Point, r2: f32) -> bool {
            let dx = p.x - center.x;
            let dy = p.y - center.y;
            dx * dx + dy * dy <= r2
        }

        #[inline]
        fn far_apart(a: StrokePoint, b: StrokePoint) -> bool {
            let dx = a.x - b.x;
            let dy = a.y - b.y;
            dx * dx + dy * dy > 1e-8
        }

        if self.points.len() == 1 {
            return is_inside(self.points[0], center, r2);
        }

        let mut modified = false;
        let mut current: Vec<StrokePoint> = Vec::new();
        let mut prev_in = is_inside(self.points[0], center, r2);

        for seg_idx in 0..(self.points.len() - 1) {
            let a = self.points[seg_idx];
            let b = self.points[seg_idx + 1];
            let a_in = prev_in;
            let b_in = is_inside(b, center, r2);
            prev_in = b_in;

            if a_in && b_in {
                modified = true;
                if current.len() >= 2 {
                    out.push(Stroke {
                        id: next_id(),
                        page_index: self.page_index,
                        tool: self.tool,
                        style: self.style,
                        color: self.color,
                        base_width: self.base_width,
                        points: std::mem::take(&mut current),
                        layer_id: self.layer_id,
                    });
                } else {
                    current.clear();
                }
                continue;
            }

            if !a_in && !b_in {
                // Fast segment-bbox vs eraser-bbox cull: skip quadratic solver on non-overlapping segments.
                if (a.x < ex0 && b.x < ex0)
                    || (a.x > ex1 && b.x > ex1)
                    || (a.y < ey0 && b.y < ey0)
                    || (a.y > ey1 && b.y > ey1)
                {
                    if modified {
                        if current.is_empty() {
                            current.push(a);
                        }
                        current.push(b);
                    }
                    continue;
                }

                let (roots, roots_len) = segment_circle_intersections(a.pos(), b.pos(), center, r2);
                if roots_len == 2 {
                    // Segment enters and exits the eraser circle: split into two!
                    if !modified {
                        modified = true;
                        current.reserve(seg_idx + 2);
                        current.extend_from_slice(&self.points[..=seg_idx]);
                    } else if current.is_empty() {
                        current.push(a);
                    }
                    let p_enter = a.lerp(b, roots[0]);
                    let p_exit = a.lerp(b, roots[1]);
                    if current.last().map_or(true, |&last| far_apart(last, p_enter)) {
                        current.push(p_enter);
                    }
                    if current.len() >= 2 {
                        out.push(Stroke {
                            id: next_id(),
                            page_index: self.page_index,
                            tool: self.tool,
                            style: self.style,
                            color: self.color,
                            base_width: self.base_width,
                            points: std::mem::take(&mut current),
                            layer_id: self.layer_id,
                        });
                    } else {
                        current.clear();
                    }
                    current.reserve((self.points.len() - seg_idx).min(128));
                    current.push(p_exit);
                    if far_apart(p_exit, b) {
                        current.push(b);
                    }
                } else if modified {
                    if current.is_empty() {
                        current.push(a);
                    }
                    current.push(b);
                }
            } else if !a_in && b_in {
                // Segment enters eraser circle and ends inside
                if !modified {
                    modified = true;
                    current.reserve(seg_idx + 2);
                    current.extend_from_slice(&self.points[..=seg_idx]);
                } else if current.is_empty() {
                    current.push(a);
                }
                let (roots, roots_len) = segment_circle_intersections(a.pos(), b.pos(), center, r2);
                let t = if roots_len > 0 { roots[0] } else { 0.5 };
                let p_enter = a.lerp(b, t);
                if current.last().map_or(true, |&last| far_apart(last, p_enter)) {
                    current.push(p_enter);
                }
                if current.len() >= 2 {
                    out.push(Stroke {
                        id: next_id(),
                        page_index: self.page_index,
                        tool: self.tool,
                        style: self.style,
                        color: self.color,
                        base_width: self.base_width,
                        points: std::mem::take(&mut current),
                        layer_id: self.layer_id,
                    });
                } else {
                    current.clear();
                }
            } else {
                // a_in && !b_in: Segment exits eraser circle
                modified = true;
                let (roots, roots_len) = segment_circle_intersections(a.pos(), b.pos(), center, r2);
                let t = if roots_len > 0 {
                    roots[roots_len - 1]
                } else {
                    0.5
                };
                let p_exit = a.lerp(b, t);
                current.clear();
                if current.capacity() == 0 {
                    current.reserve((self.points.len() - seg_idx).min(128));
                }
                current.push(p_exit);
                if far_apart(p_exit, b) {
                    current.push(b);
                }
            }
        }

        if !modified {
            return false;
        }

        if current.len() >= 2 {
            out.push(Stroke {
                id: next_id(),
                page_index: self.page_index,
                tool: self.tool,
                style: self.style,
                color: self.color,
                base_width: self.base_width,
                points: current,
                layer_id: self.layer_id,
            });
        }

        true
    }
}

/// Returns sorted intersection parameters `t` in `[0.0, 1.0]` where segment `a -> b` crosses circle `(c, sqrt(r2))`.
/// Uses stack storage `([f32; 2], usize)` with zero heap allocations and no sort (`t1 <= t2` always).
#[inline]
fn segment_circle_intersections(a: Point, b: Point, c: Point, r2: f32) -> ([f32; 2], usize) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let qa = dx * dx + dy * dy;
    if qa < 1e-8 {
        return ([0.0; 2], 0);
    }
    let fx = a.x - c.x;
    let fy = a.y - c.y;
    let b_half = fx * dx + fy * dy;
    let qc = fx * fx + fy * fy - r2;

    let disc = b_half * b_half - qa * qc;
    if disc < 0.0 {
        return ([0.0; 2], 0);
    }
    let sqrt_d = disc.sqrt();
    let inv_qa = 1.0 / qa;
    let t1 = (-b_half - sqrt_d) * inv_qa;
    let t2 = (-b_half + sqrt_d) * inv_qa;

    let mut out = [0.0; 2];
    let mut len = 0usize;
    if (0.0..=1.0).contains(&t1) {
        out[len] = t1;
        len += 1;
    }
    if (0.0..=1.0).contains(&t2) && (t2 - t1) > 1e-5 {
        out[len] = t2;
        len += 1;
    }
    (out, len)
}
