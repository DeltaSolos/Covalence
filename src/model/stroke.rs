use serde::{Deserialize, Serialize};

use crate::model::geometry::{Point, Rect};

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
    /// RGBA color bytes.
    pub color: [u8; 4],
    /// Base stroke width in PDF points.
    pub base_width: f32,
    pub points: Vec<StrokePoint>,
}

impl Stroke {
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

    pub fn translate(&mut self, dx: f32, dy: f32) {
        for p in &mut self.points {
            p.x += dx;
            p.y += dy;
        }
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
        if self.points.is_empty() {
            return 0.0;
        }
        if self.points.len() == 1 {
            return if sel.contains_point(self.points[0].pos()) {
                1.0
            } else {
                0.0
            };
        }
        let mut total_len = 0.0_f32;
        let mut inside_len = 0.0_f32;
        for win in self.points.windows(2) {
            let a = win[0].pos();
            let b = win[1].pos();
            let seg_len = a.dist(b);
            if seg_len <= 1e-5 {
                continue;
            }
            total_len += seg_len;
            // Sample 5 midpoints along each segment for fast accurate containment fraction
            let mut hits = 0_u32;
            const SAMPLES: u32 = 5;
            for i in 0..SAMPLES {
                let t = (i as f32 + 0.5) / (SAMPLES as f32);
                let p = Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
                if sel.contains_point(p) {
                    hits += 1;
                }
            }
            inside_len += seg_len * (hits as f32 / SAMPLES as f32);
        }
        if total_len <= 1e-5 {
            return if sel.contains_point(self.points[0].pos()) {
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
        let bbox = self.bounding_box()?;
        let eraser_bbox = Rect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        );
        if !bbox.intersects(&eraser_bbox) {
            return None;
        }

        let r2 = radius * radius;
        let is_inside = |p: StrokePoint| {
            let dx = p.x - center.x;
            let dy = p.y - center.y;
            dx * dx + dy * dy <= r2
        };

        if self.points.len() == 1 {
            return if is_inside(self.points[0]) {
                Some(Vec::new())
            } else {
                None
            };
        }

        let mut modified = false;
        let mut pieces: Vec<Vec<StrokePoint>> = Vec::new();
        let mut current: Vec<StrokePoint> = Vec::new();

        for win in self.points.windows(2) {
            let a = win[0];
            let b = win[1];
            let a_in = is_inside(a);
            let b_in = is_inside(b);

            if a_in && b_in {
                modified = true;
                if current.len() >= 2 {
                    pieces.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
                continue;
            }

            let roots = segment_circle_intersections(a.pos(), b.pos(), center, radius);
            if !a_in && !b_in {
                if roots.len() == 2 {
                    // Segment enters and exits the eraser circle: split into two!
                    modified = true;
                    let t0 = roots[0];
                    let t1 = roots[1];
                    let p_enter = a.lerp(b, t0);
                    let p_exit = a.lerp(b, t1);
                    if current.is_empty() {
                        current.push(a);
                    }
                    if current.last().map_or(true, |last| last.pos().dist(p_enter.pos()) > 1e-4) {
                        current.push(p_enter);
                    }
                    if current.len() >= 2 {
                        pieces.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                    current.push(p_exit);
                    if p_exit.pos().dist(b.pos()) > 1e-4 {
                        current.push(b);
                    }
                } else {
                    if current.is_empty() {
                        current.push(a);
                    }
                    current.push(b);
                }
            } else if !a_in && b_in {
                // Segment enters eraser circle and ends inside
                modified = true;
                let t = roots.first().copied().unwrap_or(0.5);
                let p_enter = a.lerp(b, t);
                if current.is_empty() {
                    current.push(a);
                }
                if current.last().map_or(true, |last| last.pos().dist(p_enter.pos()) > 1e-4) {
                    current.push(p_enter);
                }
                if current.len() >= 2 {
                    pieces.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
            } else {
                // a_in && !b_in: Segment exits eraser circle
                modified = true;
                let t = roots.last().copied().unwrap_or(0.5);
                let p_exit = a.lerp(b, t);
                current.clear();
                current.push(p_exit);
                if p_exit.pos().dist(b.pos()) > 1e-4 {
                    current.push(b);
                }
            }
        }

        if !modified {
            return None;
        }

        if current.len() >= 2 {
            pieces.push(current);
        }

        let result = pieces
            .into_iter()
            .filter(|pts| pts.len() >= 2)
            .map(|pts| Stroke {
                id: next_id(),
                page_index: self.page_index,
                tool: self.tool,
                color: self.color,
                base_width: self.base_width,
                points: pts,
            })
            .collect();

        Some(result)
    }
}

/// Returns sorted intersection parameters `t` in `[0.0, 1.0]` where segment `a -> b` crosses circle `(c, r)`.
fn segment_circle_intersections(a: Point, b: Point, c: Point, r: f32) -> Vec<f32> {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let fx = a.x - c.x;
    let fy = a.y - c.y;

    let qa = dx * dx + dy * dy;
    if qa < 1e-8 {
        return Vec::new();
    }
    let qb = 2.0 * (fx * dx + fy * dy);
    let qc = fx * fx + fy * fy - r * r;

    let disc = qb * qb - 4.0 * qa * qc;
    if disc < 0.0 {
        return Vec::new();
    }
    let sqrt_d = disc.sqrt();
    let t1 = (-qb - sqrt_d) / (2.0 * qa);
    let t2 = (-qb + sqrt_d) / (2.0 * qa);

    let mut out = Vec::with_capacity(2);
    if (0.0..=1.0).contains(&t1) {
        out.push(t1);
    }
    if (0.0..=1.0).contains(&t2) && (t2 - t1).abs() > 1e-5 {
        out.push(t2);
    }
    out.sort_by(|u, v| u.partial_cmp(v).unwrap_or(std::cmp::Ordering::Equal));
    out
}
