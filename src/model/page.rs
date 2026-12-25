use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::model::field::{cmp_reading_order, FieldId, FieldSource, FillableField};
use crate::model::geometry::{MarginExpansion, Rect};
use crate::model::shape::Shape;
use crate::model::stroke::Stroke;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageGuide {
    Blank,
    DotGrid,
    Ruled,
    Graph,
}

impl PageGuide {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Blank => 0,
            Self::DotGrid => 1,
            Self::Ruled => 2,
            Self::Graph => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::DotGrid,
            2 => Self::Ruled,
            3 => Self::Graph,
            _ => Self::Blank,
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "blank" | "none" => Some(Self::Blank),
            "dot" | "dots" | "dotgrid" | "dot-grid" | "dot_grid" => Some(Self::DotGrid),
            "ruled" | "lined" | "lines" => Some(Self::Ruled),
            "graph" | "grid" => Some(Self::Graph),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageKind {
    /// Protected original page from `.covalence/<name>.orig.pdf`.
    Original { orig_page_index: usize },
    /// User- or MCP-inserted blank canvas page (may be reordered/deleted).
    BlankInserted { guide: PageGuide },
}

impl PageKind {
    pub fn is_original(&self) -> bool {
        matches!(self, Self::Original { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub rect: Rect,
    pub confidence: f32,
    pub font_size: Option<f32>,
    pub font_name: Option<String>,
}

/// Detected raster figure/diagram/photo embedded in a PDF page (exposed to MCP & used to avoid
/// false-positive fillable fields inside illustrations).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectedImage {
    pub id: String,
    pub page_index: usize,
    pub rect: Rect,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub caption: Option<String>,
    pub is_full_page_scan: bool,
}

/// User-placed PNG image snippet embedded on a page (e.g., from Region Snipping -> Place Right).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacedImage {
    pub id: String,
    pub rect: Rect,
    pub width_px: u32,
    pub height_px: u32,
    pub png_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageState {
    pub kind: PageKind,
    pub base_width: f32,
    pub base_height: f32,
    pub margins: MarginExpansion,
    /// Guide pattern rendered in expanded margins around this page (Blank / DotGrid / Ruled / Graph).
    #[serde(default = "default_page_guide")]
    pub margin_guide: PageGuide,
    /// Per-page clockwise rotation in degrees (`0`, `90`, `180`, `270`).
    #[serde(default)]
    pub rotation_deg: u16,
    pub scanned: bool,
    pub needs_invisible_ocr_layer: bool,
    pub ocr_words: Vec<OcrWord>,
    pub fields: Vec<FillableField>,
    #[serde(default)]
    pub detected_images: Vec<DetectedImage>,
    #[serde(default)]
    pub placed_images: Vec<PlacedImage>,
    pub strokes: Vec<Stroke>,
    pub shapes: Vec<Shape>,
}

fn default_page_guide() -> PageGuide {
    PageGuide::Blank
}

impl PageState {
    pub fn new_original(orig_page_index: usize, width: f32, height: f32) -> Self {
        Self {
            kind: PageKind::Original { orig_page_index },
            base_width: width,
            base_height: height,
            margins: MarginExpansion::ZERO,
            margin_guide: PageGuide::Blank,
            rotation_deg: 0,
            scanned: false,
            needs_invisible_ocr_layer: false,
            ocr_words: Vec::new(),
            fields: Vec::new(),
            detected_images: Vec::new(),
            placed_images: Vec::new(),
            strokes: Vec::new(),
            shapes: Vec::new(),
        }
    }

    pub fn new_blank(width: f32, height: f32, guide: PageGuide) -> Self {
        Self {
            kind: PageKind::BlankInserted { guide },
            base_width: width,
            base_height: height,
            margins: MarginExpansion::ZERO,
            margin_guide: guide,
            rotation_deg: 0,
            scanned: true,
            needs_invisible_ocr_layer: false,
            ocr_words: Vec::new(),
            fields: Vec::new(),
            detected_images: Vec::new(),
            placed_images: Vec::new(),
            strokes: Vec::new(),
            shapes: Vec::new(),
        }
    }

    /// Base width accounting for 90°/270° single-page rotation.
    pub fn effective_base_width(&self) -> f32 {
        if self.rotation_deg % 180 == 90 {
            self.base_height
        } else {
            self.base_width
        }
    }

    /// Base height accounting for 90°/270° single-page rotation.
    pub fn effective_base_height(&self) -> f32 {
        if self.rotation_deg % 180 == 90 {
            self.base_width
        } else {
            self.base_height
        }
    }

    pub fn total_width(&self) -> f32 {
        self.margins.total_width(self.effective_base_width())
    }

    pub fn total_height(&self) -> f32 {
        self.margins.total_height(self.effective_base_height())
    }

    pub fn total_rect(&self) -> Rect {
        self.margins
            .total_rect(self.effective_base_width(), self.effective_base_height())
    }

    /// Active (non-deleted) fields sorted in reading order.
    pub fn active_fields(&self) -> Vec<&FillableField> {
        let mut v: Vec<&FillableField> = Vec::with_capacity(self.fields.len());
        for f in &self.fields {
            if !f.deleted {
                v.push(f);
            }
        }
        let already_sorted = v
            .windows(2)
            .all(|w| cmp_reading_order(w[0], w[1]) != std::cmp::Ordering::Greater);
        if !already_sorted {
            v.sort_by(|a, b| cmp_reading_order(a, b));
        }
        v
    }

    pub fn find_field(&self, id: &FieldId) -> Option<&FillableField> {
        self.fields.iter().find(|f| &f.id == id && !f.deleted)
    }

    pub fn find_field_mut(&mut self, id: &FieldId) -> Option<&mut FillableField> {
        self.fields.iter_mut().find(|f| &f.id == id && !f.deleted)
    }

    pub fn merge_scan_results_full(
        &mut self,
        ocr_words: Vec<OcrWord>,
        detected_fields: Vec<FillableField>,
        detected_images: Vec<DetectedImage>,
        is_scanned_image_page: bool,
    ) {
        self.detected_images = detected_images;
        self.merge_scan_results(ocr_words, detected_fields, is_scanned_image_page);
    }

    /// Merges newly detected fields into this page while preserving all user-created,
    /// user-edited, or user-deleted fields (Spec §5).
    pub fn merge_scan_results(
        &mut self,
        ocr_words: Vec<OcrWord>,
        detected_fields: Vec<FillableField>,
        is_scanned_image_page: bool,
    ) {
        self.ocr_words = ocr_words;
        self.scanned = true;
        self.needs_invisible_ocr_layer = is_scanned_image_page;

        // Move preserved (manual, user-modified, and soft-deleted) fields without cloning.
        let mut merged: Vec<FillableField> = std::mem::take(&mut self.fields)
            .into_iter()
            .filter(|f| f.source == FieldSource::Manual || f.user_modified || f.deleted)
            .collect();

        if detected_fields.is_empty() {
            if !merged
                .windows(2)
                .all(|w| cmp_reading_order(&w[0], &w[1]) != std::cmp::Ordering::Greater)
            {
                merged.sort_by(cmp_reading_order);
            }
            self.fields = merged;
            return;
        }

        let total_est = merged.len() + detected_fields.len();
        merged.reserve(detected_fields.len());

        if total_est <= 24 {
            for cand in detected_fields {
                let collides = merged.iter().any(|existing| {
                    existing.id == cand.id
                        || (existing.rect.intersects(&cand.rect)
                            && existing.rect.containment_in(&cand.rect) > 0.65
                            && cand.rect.containment_in(&existing.rect) > 0.65)
                });
                if !collides {
                    merged.push(cand);
                }
            }
        } else {
            // Fast Y-band spatial index + O(1) ID lookup for dense tables/forms.
            const NUM_BUCKETS: usize = 64;
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for f in merged.iter().chain(detected_fields.iter()) {
                min_y = min_y.min(f.rect.y);
                max_y = max_y.max(f.rect.bottom());
            }
            let span = (max_y - min_y).max(1.0);
            let inv_band = (NUM_BUCKETS as f32) / span;
            let bucket_range = |r: &Rect| -> (usize, usize) {
                let b0 = (((r.y - min_y) * inv_band).floor() as isize)
                    .clamp(0, (NUM_BUCKETS - 1) as isize) as usize;
                let b1 = (((r.bottom() - min_y) * inv_band).floor() as isize)
                    .clamp(0, (NUM_BUCKETS - 1) as isize) as usize;
                (b0, b1)
            };

            let mut seen_ids: HashSet<FieldId> = HashSet::with_capacity(total_est);
            let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); NUM_BUCKETS];
            for (idx, f) in merged.iter().enumerate() {
                seen_ids.insert(f.id.clone());
                let (b0, b1) = bucket_range(&f.rect);
                for b in &mut buckets[b0..=b1] {
                    b.push(idx);
                }
            }

            for cand in detected_fields {
                if seen_ids.contains(&cand.id) {
                    continue;
                }
                let (b0, b1) = bucket_range(&cand.rect);
                let mut collides = false;
                'search: for b in &buckets[b0..=b1] {
                    for &existing_idx in b {
                        let er = &merged[existing_idx].rect;
                        if er.intersects(&cand.rect)
                            && er.containment_in(&cand.rect) > 0.65
                            && cand.rect.containment_in(er) > 0.65
                        {
                            collides = true;
                            break 'search;
                        }
                    }
                }
                if !collides {
                    let new_idx = merged.len();
                    seen_ids.insert(cand.id.clone());
                    for b in &mut buckets[b0..=b1] {
                        b.push(new_idx);
                    }
                    merged.push(cand);
                }
            }
        }

        if !merged
            .windows(2)
            .all(|w| cmp_reading_order(&w[0], &w[1]) != std::cmp::Ordering::Greater)
        {
            merged.sort_by(cmp_reading_order);
        }
        self.fields = merged;
    }

    /// Auto-expand white page margins if `rect` extends past the current visual canvas bounds.
    /// Returns `Some(new_margins)` if expansion occurred.
    pub fn expand_to_fit(&mut self, rect: Rect, padding: f32) -> Option<MarginExpansion> {
        let mut m = self.margins;
        let mut changed = false;

        if rect.x < -m.left {
            m.left = (-rect.x + padding).max(0.0);
            changed = true;
        }
        if rect.y < -m.top {
            m.top = (-rect.y + padding).max(0.0);
            changed = true;
        }
        if rect.right() > self.base_width + m.right {
            m.right = (rect.right() - self.base_width + padding).max(0.0);
            changed = true;
        }
        if rect.bottom() > self.base_height + m.bottom {
            m.bottom = (rect.bottom() - self.base_height + padding).max(0.0);
            changed = true;
        }
        if changed {
            self.margins = m;
            Some(m)
        } else {
            None
        }
    }
}
