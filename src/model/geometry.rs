use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn dist(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }
}

/// Top-down rectangle in page coordinates (points, 72 pt = 1 inch).
/// Coordinates are relative to the original page's top-left (0, 0).
/// Expanded margins extend into negative x/y (left/top) and past base width/height (right/bottom).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: w.max(0.0),
            h: h.max(0.0),
        }
    }

    pub fn from_points(a: Point, b: Point) -> Self {
        let x0 = a.x.min(b.x);
        let y0 = a.y.min(b.y);
        let x1 = a.x.max(b.x);
        let y1 = a.y.max(b.y);
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn from_ltrb(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0))
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    #[inline]
    pub fn center(&self) -> Point {
        Point::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    #[inline]
    pub fn area(&self) -> f32 {
        self.w.max(0.0) * self.h.max(0.0)
    }

    #[inline]
    pub fn contains_point(&self, p: Point) -> bool {
        p.x >= self.x && p.x <= self.right() && p.y >= self.y && p.y <= self.bottom()
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn translate(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    pub fn inflate(&self, pad: f32) -> Rect {
        Rect::new(
            self.x - pad,
            self.y - pad,
            (self.w + pad * 2.0).max(0.0),
            (self.h + pad * 2.0).max(0.0),
        )
    }

    /// Fraction of `self` contained inside `container` (0.0..=1.0).
    /// Handles degenerate zero-area lines gracefully by measuring length inside container.
    pub fn containment_in(&self, container: &Rect) -> f32 {
        let a = self.area();
        if a > 1e-4 {
            match self.intersection(container) {
                Some(inter) => (inter.area() / a).clamp(0.0, 1.0),
                None => 0.0,
            }
        } else if self.w > 1e-4 {
            // Horizontal line
            if self.y < container.y || self.y > container.bottom() {
                return 0.0;
            }
            let x0 = self.x.max(container.x);
            let x1 = self.right().min(container.right());
            ((x1 - x0).max(0.0) / self.w).clamp(0.0, 1.0)
        } else if self.h > 1e-4 {
            // Vertical line
            if self.x < container.x || self.x > container.right() {
                return 0.0;
            }
            let y0 = self.y.max(container.y);
            let y1 = self.bottom().min(container.bottom());
            ((y1 - y0).max(0.0) / self.h).clamp(0.0, 1.0)
        } else if container.contains_point(Point::new(self.x, self.y)) {
            1.0
        } else {
            0.0
        }
    }
}

/// Independent 4-side white Margin Expansion in PDF points (non-negative).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct MarginExpansion {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl MarginExpansion {
    pub const ZERO: Self = Self {
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        left: 0.0,
    };

    pub fn is_zero(&self) -> bool {
        self.top <= 0.0 && self.right <= 0.0 && self.bottom <= 0.0 && self.left <= 0.0
    }

    pub fn clamp_non_negative(&mut self) {
        self.top = self.top.max(0.0);
        self.right = self.right.max(0.0);
        self.bottom = self.bottom.max(0.0);
        self.left = self.left.max(0.0);
    }

    /// Total visual page rectangle in page coordinates (origin at original PDF top-left).
    pub fn total_rect(&self, base_w: f32, base_h: f32) -> Rect {
        Rect::new(
            -self.left,
            -self.top,
            base_w + self.left + self.right,
            base_h + self.top + self.bottom,
        )
    }

    pub fn total_width(&self, base_w: f32) -> f32 {
        base_w + self.left + self.right
    }

    pub fn total_height(&self, base_h: f32) -> f32 {
        base_h + self.top + self.bottom
    }
}

/// Independent 4-side non-destructive PDF page crop in PDF points (non-negative).
/// Visible PDF slice is `[left .. eff_base_w - right]` × `[top .. eff_base_h - bottom]`,
/// always preserving at least `MIN_VISIBLE_PT` (`72.0 pt`) in width & height when possible.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PageCrop {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl PageCrop {
    pub const ZERO: Self = Self {
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        left: 0.0,
    };

    pub const MIN_VISIBLE_PT: f32 = 72.0;

    #[inline]
    pub fn is_zero(&self) -> bool {
        self.top <= 0.0 && self.right <= 0.0 && self.bottom <= 0.0 && self.left <= 0.0
    }

    /// Clamps crop amounts non-negatively so the remaining visible PDF slice has at least
    /// `MIN_VISIBLE_PT` (`72.0 pt`, or `base_w`/`base_h` if smaller than `72.0`) in both axes.
    pub fn clamp_for_base(&mut self, base_w: f32, base_h: f32) {
        self.top = self.top.max(0.0);
        self.right = self.right.max(0.0);
        self.bottom = self.bottom.max(0.0);
        self.left = self.left.max(0.0);
        let min_w = Self::MIN_VISIBLE_PT.min(base_w.max(1.0));
        let min_h = Self::MIN_VISIBLE_PT.min(base_h.max(1.0));
        let max_x_crop = (base_w - min_w).max(0.0);
        let max_y_crop = (base_h - min_h).max(0.0);
        if self.left + self.right > max_x_crop {
            let excess = (self.left + self.right) - max_x_crop;
            if self.right >= self.left {
                self.right = (self.right - excess).max(0.0);
                if self.left + self.right > max_x_crop {
                    self.left = (max_x_crop - self.right).max(0.0);
                }
            } else {
                self.left = (self.left - excess).max(0.0);
                if self.left + self.right > max_x_crop {
                    self.right = (max_x_crop - self.left).max(0.0);
                }
            }
        }
        if self.top + self.bottom > max_y_crop {
            let excess = (self.top + self.bottom) - max_y_crop;
            if self.bottom >= self.top {
                self.bottom = (self.bottom - excess).max(0.0);
                if self.top + self.bottom > max_y_crop {
                    self.top = (max_y_crop - self.bottom).max(0.0);
                }
            } else {
                self.top = (self.top - excess).max(0.0);
                if self.top + self.bottom > max_y_crop {
                    self.bottom = (max_y_crop - self.top).max(0.0);
                }
            }
        }
    }
}

/// Ray-casting point-in-polygon test in page coordinates.
#[inline]
pub fn point_in_polygon(p: Point, poly: &[Point]) -> bool {
    if poly.len() < 3 {
        return false;
    }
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

/// Axis-aligned bounding box of a polygon (or `None` if empty).
pub fn polygon_bbox(poly: &[Point]) -> Option<Rect> {
    let first = poly.first()?;
    let mut min_x = first.x;
    let mut max_x = first.x;
    let mut min_y = first.y;
    let mut max_y = first.y;
    for p in &poly[1..] {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Some(Rect::from_ltrb(min_x, min_y, max_x, max_y))
}

/// Points per centimeter in PDF coordinate space (`72 pt / 2.54 cm`).
pub const PT_PER_CM: f32 = 72.0 / 2.54;
/// Points per millimeter in PDF coordinate space (`72 pt / 25.4 mm`).
pub const PT_PER_MM: f32 = 72.0 / 25.4;

/// Interactive editor-only Geometry Tool overlays (never exported to PDF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeometryToolKind {
    Ruler,
    SetSquare,
    Protractor,
}

impl GeometryToolKind {
    pub const ALL: [Self; 3] = [Self::Ruler, Self::SetSquare, Self::Protractor];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ruler => "Ruler",
            Self::SetSquare => "Set Square",
            Self::Protractor => "Protractor",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Ruler => "Ruler",
            Self::SetSquare => "Set Sq",
            Self::Protractor => "Protr.",
        }
    }
}

/// Active geometry tool snap constraint locked on pen-down when drawing near an edge or arc.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GeometrySnapLock {
    /// Straight edge defined by origin point `a` and unit direction `(ux, uy)`, clamped to `[0, len]`.
    StraightEdge {
        a: Point,
        ux: f32,
        uy: f32,
        len: f32,
        start_t: f32,
        angle_deg: f32,
    },
    /// Semicircular protractor arc centered at `center` with radius `radius` and tool rotation `base_angle_rad`.
    ProtractorArc {
        center: Point,
        radius: f32,
        base_angle_rad: f32,
        start_local_deg: f32,
    },
}

/// State of an active semi-transparent interactive Geometry Tool overlay on a page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeometryToolState {
    pub kind: GeometryToolKind,
    pub page_index: usize,
    /// Anchor/center in page points.
    pub center: Point,
    /// Rotation angle in degrees (clockwise in screen/page top-down coordinates).
    pub angle_deg: f32,
    /// Primary size in PDF points (Ruler length = 12 cm, Set Square leg = 8 cm, Protractor radius = 4.5 cm).
    pub size_pt: f32,
}

impl GeometryToolState {
    pub fn new(kind: GeometryToolKind, page_index: usize, center: Point) -> Self {
        let size_pt = match kind {
            GeometryToolKind::Ruler => 12.0 * PT_PER_CM,     // ~340 pt (12 cm)
            GeometryToolKind::SetSquare => 8.0 * PT_PER_CM,  // ~227 pt (8 cm legs)
            GeometryToolKind::Protractor => 4.5 * PT_PER_CM, // ~127.5 pt radius
        };
        Self {
            kind,
            page_index,
            center,
            angle_deg: 0.0,
            size_pt,
        }
    }

    #[inline]
    pub fn angle_rad(&self) -> f32 {
        self.angle_deg.to_radians()
    }

    /// Transforms a local tool coordinate `(lx, ly)` into page coordinates.
    #[inline]
    pub fn local_to_page(&self, lx: f32, ly: f32) -> Point {
        let (s, c) = self.angle_rad().sin_cos();
        Point::new(
            self.center.x + lx * c - ly * s,
            self.center.y + lx * s + ly * c,
        )
    }

    /// Transforms a page coordinate into local tool coordinates.
    #[inline]
    pub fn page_to_local(&self, p: Point) -> Point {
        let dx = p.x - self.center.x;
        let dy = p.y - self.center.y;
        let (s, c) = self.angle_rad().sin_cos();
        Point::new(dx * c + dy * s, -dx * s + dy * c)
    }

    /// Ruler width (thickness) in PDF points.
    #[inline]
    pub fn ruler_thickness(&self) -> f32 {
        44.0
    }

    /// Returns the page-space position of the interactive rotation handle knob.
    pub fn rotate_handle_pos(&self) -> Point {
        match self.kind {
            GeometryToolKind::Ruler => {
                self.local_to_page(self.size_pt * 0.5 + 16.0, 0.0)
            }
            GeometryToolKind::SetSquare => {
                // Outside the hypotenuse midpoint
                let half = self.size_pt * 0.5;
                self.local_to_page(half * 0.55 + 16.0, -half * 0.55 - 16.0)
            }
            GeometryToolKind::Protractor => {
                self.local_to_page(0.0, -(self.size_pt + 16.0))
            }
        }
    }

    /// Snaps an angle subtly when within `2.5°` of any multiple of `15°` (0, 15, 30, 45, 60, 90, ...).
    pub fn snap_angle(deg: f32, force_15: bool) -> f32 {
        let mut norm = deg % 360.0;
        if norm > 180.0 {
            norm -= 360.0;
        } else if norm <= -180.0 {
            norm += 360.0;
        }
        let nearest = (norm / 15.0).round() * 15.0;
        if force_15 || (norm - nearest).abs() <= 2.5 {
            if nearest.abs() < 1e-4 || (nearest.abs() - 180.0).abs() < 1e-4 && nearest < 0.0 {
                0.0
            } else {
                nearest
            }
        } else {
            norm
        }
    }

    /// Returns `true` if `page_pos` hits the rotation handle knob (within `hit_r` page points).
    pub fn hit_test_rotate_handle(&self, page_pos: Point, hit_r: f32) -> bool {
        self.rotate_handle_pos().dist(page_pos) <= hit_r
    }

    /// Returns `true` if `page_pos` lies inside the draggable body of the geometry tool.
    pub fn hit_test_body(&self, page_pos: Point) -> bool {
        let lp = self.page_to_local(page_pos);
        match self.kind {
            GeometryToolKind::Ruler => {
                let hw = self.size_pt * 0.5;
                let hh = self.ruler_thickness() * 0.5;
                lp.x >= -hw && lp.x <= hw && lp.y >= -hh && lp.y <= hh
            }
            GeometryToolKind::SetSquare => {
                // Right triangle with right angle at (-s/3, +s/3), horizontal leg +s, vertical leg -s
                let s = self.size_pt;
                let ox = -s / 3.0;
                let oy = s / 3.0;
                let u = lp.x - ox;
                let v = oy - lp.y;
                u >= 0.0 && v >= 0.0 && (u + v) <= s
            }
            GeometryToolKind::Protractor => {
                // Upper semicircle centered at (0, 0) with radius `size_pt` (ly <= 8.0 base lip)
                let r = self.size_pt;
                lp.y <= 10.0 && lp.y >= -r && (lp.x * lp.x + lp.y * lp.y) <= (r + 4.0) * (r + 4.0)
            }
        }
    }

    /// Returns the page-space straight edges `(start, end)` of this geometry tool.
    pub fn straight_edges(&self) -> Vec<(Point, Point)> {
        match self.kind {
            GeometryToolKind::Ruler => {
                let hw = self.size_pt * 0.5;
                let hh = self.ruler_thickness() * 0.5;
                vec![
                    (self.local_to_page(-hw, -hh), self.local_to_page(hw, -hh)),
                    (self.local_to_page(-hw, hh), self.local_to_page(hw, hh)),
                ]
            }
            GeometryToolKind::SetSquare => {
                let s = self.size_pt;
                let ox = -s / 3.0;
                let oy = s / 3.0;
                let p0 = self.local_to_page(ox, oy);          // 90° corner
                let p1 = self.local_to_page(ox + s, oy);      // horizontal leg end
                let p2 = self.local_to_page(ox, oy - s);      // vertical leg end
                vec![(p0, p1), (p0, p2), (p1, p2)]
            }
            GeometryToolKind::Protractor => {
                let r = self.size_pt;
                vec![(self.local_to_page(-r, 0.0), self.local_to_page(r, 0.0))]
            }
        }
    }

    /// Attempts to lock a pen/highlighter start point onto the nearest straight edge or protractor arc
    /// if within `snap_dist_pt` PDF points. Returns `(snapped_point, lock)`.
    pub fn try_snap_start(
        &self,
        page_pos: Point,
        snap_dist_pt: f32,
    ) -> Option<(Point, GeometrySnapLock)> {
        let mut best_dist = snap_dist_pt;
        let mut best: Option<(Point, GeometrySnapLock)> = None;

        // Check straight edges
        for (a, b) in self.straight_edges() {
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let len = (dx * dx + dy * dy).sqrt();
            if len < 1e-3 {
                continue;
            }
            let ux = dx / len;
            let uy = dy / len;
            let t = ((page_pos.x - a.x) * ux + (page_pos.y - a.y) * uy).clamp(0.0, len);
            let proj = Point::new(a.x + ux * t, a.y + uy * t);
            let d = page_pos.dist(proj);
            if d < best_dist {
                best_dist = d;
                let edge_angle = dy.atan2(dx).to_degrees();
                best = Some((
                    proj,
                    GeometrySnapLock::StraightEdge {
                        a,
                        ux,
                        uy,
                        len,
                        start_t: t,
                        angle_deg: edge_angle,
                    },
                ));
            }
        }

        // Check Protractor outer semicircular arc
        if self.kind == GeometryToolKind::Protractor {
            let lp = self.page_to_local(page_pos);
            if lp.y <= 12.0 {
                let r = self.size_pt;
                let dist_center = (lp.x * lp.x + lp.y * lp.y).sqrt();
                let radial_err = (dist_center - r).abs();
                if radial_err < best_dist {
                    let local_ang = (-lp.y).atan2(lp.x).clamp(0.0, std::f32::consts::PI);
                    let snapped_local = Point::new(r * local_ang.cos(), -r * local_ang.sin());
                    let snapped_page = self.local_to_page(snapped_local.x, snapped_local.y);
                    best = Some((
                        snapped_page,
                        GeometrySnapLock::ProtractorArc {
                            center: self.center,
                            radius: r,
                            base_angle_rad: self.angle_rad(),
                            start_local_deg: local_ang.to_degrees(),
                        },
                    ));
                }
            }
        }

        best
    }

    /// Projects a moving pen/highlighter point onto an active `GeometrySnapLock` and formats
    /// a live length (cm/mm + angle) or arc angle (°) readout.
    pub fn snap_motion(lock: GeometrySnapLock, page_pos: Point) -> (Point, String) {
        match lock {
            GeometrySnapLock::StraightEdge {
                a,
                ux,
                uy,
                len,
                start_t,
                angle_deg,
            } => {
                let t = ((page_pos.x - a.x) * ux + (page_pos.y - a.y) * uy).clamp(0.0, len);
                let pt = Point::new(a.x + ux * t, a.y + uy * t);
                let dist_pt = (t - start_t).abs();
                let cm = dist_pt / PT_PER_CM;
                let mm = dist_pt / PT_PER_MM;
                let mut norm_ang = angle_deg % 180.0;
                if norm_ang > 90.0 {
                    norm_ang -= 180.0;
                } else if norm_ang < -90.0 {
                    norm_ang += 180.0;
                }
                let readout = format!("{cm:.1} cm ({mm:.0} mm)  {:.1}°", norm_ang.abs());
                (pt, readout)
            }
            GeometrySnapLock::ProtractorArc {
                center,
                radius,
                base_angle_rad,
                start_local_deg,
            } => {
                let dx = page_pos.x - center.x;
                let dy = page_pos.y - center.y;
                let (s, c) = base_angle_rad.sin_cos();
                let lx = dx * c + dy * s;
                let ly = -dx * s + dy * c;
                let local_ang = (-ly).atan2(lx).clamp(0.0, std::f32::consts::PI);
                let slx = radius * local_ang.cos();
                let sly = -radius * local_ang.sin();
                let pt = Point::new(
                    center.x + slx * c - sly * s,
                    center.y + slx * s + sly * c,
                );
                let cur_deg = local_ang.to_degrees();
                let swept = (cur_deg - start_local_deg).abs();
                let readout = format!("{swept:.1}° ({cur_deg:.0}°)");
                (pt, readout)
            }
        }
    }
}
