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
