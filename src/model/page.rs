use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::model::field::{cmp_reading_order, FieldId, FieldSource, FillableField};
use crate::model::geometry::{MarginExpansion, PageCrop, Rect};
use crate::model::shape::Shape;
use crate::model::stroke::Stroke;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageGuide {
    Blank,
    DotGrid,
    Ruled,
    Graph,
    Cornell,
    HexGrid,
    Isometric,
    Millimeter,
}

impl PageGuide {
    pub const ALL: [Self; 8] = [
        Self::Blank,
        Self::DotGrid,
        Self::Ruled,
        Self::Graph,
        Self::Cornell,
        Self::HexGrid,
        Self::Isometric,
        Self::Millimeter,
    ];

    pub const CLASSIC: [Self; 4] = [Self::Blank, Self::DotGrid, Self::Ruled, Self::Graph];

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Blank => 0,
            Self::DotGrid => 1,
            Self::Ruled => 2,
            Self::Graph => 3,
            Self::Cornell => 4,
            Self::HexGrid => 5,
            Self::Isometric => 6,
            Self::Millimeter => 7,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::DotGrid,
            2 => Self::Ruled,
            3 => Self::Graph,
            4 => Self::Cornell,
            5 => Self::HexGrid,
            6 => Self::Isometric,
            7 => Self::Millimeter,
            _ => Self::Blank,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blank => "Blank",
            Self::DotGrid => "Dot Grid",
            Self::Ruled => "Ruled",
            Self::Graph => "Graph",
            Self::Cornell => "Cornell",
            Self::HexGrid => "Hex Grid",
            Self::Isometric => "Isometric",
            Self::Millimeter => "Millimeter",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Blank => "Blank",
            Self::DotGrid => "Dots",
            Self::Ruled => "Ruled",
            Self::Graph => "Graph",
            Self::Cornell => "Cornell",
            Self::HexGrid => "Hex",
            Self::Isometric => "Iso",
            Self::Millimeter => "mm",
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            Self::Blank => Self::DotGrid,
            Self::DotGrid => Self::Ruled,
            Self::Ruled => Self::Graph,
            Self::Graph => Self::Cornell,
            Self::Cornell => Self::HexGrid,
            Self::HexGrid => Self::Isometric,
            Self::Isometric => Self::Millimeter,
            Self::Millimeter => Self::Blank,
        }
    }

    pub fn prev_cycle(self) -> Self {
        match self {
            Self::Blank => Self::Millimeter,
            Self::DotGrid => Self::Blank,
            Self::Ruled => Self::DotGrid,
            Self::Graph => Self::Ruled,
            Self::Cornell => Self::Graph,
            Self::HexGrid => Self::Cornell,
            Self::Isometric => Self::HexGrid,
            Self::Millimeter => Self::Isometric,
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "blank" | "none" => Some(Self::Blank),
            "dot" | "dots" | "dotgrid" | "dot-grid" | "dot_grid" => Some(Self::DotGrid),
            "ruled" | "lined" | "lines" => Some(Self::Ruled),
            "graph" | "grid" => Some(Self::Graph),
            "cornell" => Some(Self::Cornell),
            "hex" | "hexgrid" | "hex-grid" | "hex_grid" | "organic" => Some(Self::HexGrid),
            "iso" | "isometric" => Some(Self::Isometric),
            "mm" | "millimeter" | "millimetre" | "engineering" => Some(Self::Millimeter),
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

fn default_image_opacity() -> f32 {
    1.0
}

fn default_image_crop_uv() -> [f32; 4] {
    [0.0, 0.0, 1.0, 1.0]
}

/// User-placed image (PNG/JPEG/WebP/BMP/SVG rasterized to PNG) embedded on a page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacedImage {
    pub id: String,
    pub rect: Rect,
    pub width_px: u32,
    pub height_px: u32,
    pub png_bytes: Vec<u8>,
    #[serde(default)]
    pub layer_id: u32,
    #[serde(default)]
    pub rotation_deg: f32,
    #[serde(default = "default_image_opacity")]
    pub opacity: f32,
    #[serde(default = "default_image_crop_uv")]
    pub crop_uv: [f32; 4],
}

impl PlacedImage {
    pub fn new(
        id: String,
        rect: Rect,
        width_px: u32,
        height_px: u32,
        png_bytes: Vec<u8>,
        layer_id: u32,
    ) -> Self {
        Self {
            id,
            rect,
            width_px,
            height_px,
            png_bytes,
            layer_id,
            rotation_deg: 0.0,
            opacity: 1.0,
            crop_uv: [0.0, 0.0, 1.0, 1.0],
        }
    }

    pub fn normalized_crop_uv(&self) -> [f32; 4] {
        let u0 = self.crop_uv[0].clamp(0.0, 0.95);
        let v0 = self.crop_uv[1].clamp(0.0, 0.95);
        let u1 = self.crop_uv[2].clamp(u0 + 0.05, 1.0);
        let v1 = self.crop_uv[3].clamp(v0 + 0.05, 1.0);
        [u0, v0, u1, v1]
    }

    pub fn is_cropped(&self) -> bool {
        let [u0, v0, u1, v1] = self.normalized_crop_uv();
        u0 > 0.002 || v0 > 0.002 || u1 < 0.998 || v1 < 0.998
    }

    pub fn has_non_default_transform(&self) -> bool {
        self.rotation_deg.abs() > 0.01
            || (self.opacity.clamp(0.05, 1.0) - 1.0).abs() > 0.002
            || self.is_cropped()
    }
}

/// Destination of an interactive PDF `/Link` annotation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PdfLinkTarget {
    InternalPage {
        page_index: usize,
        y_pt: Option<f32>,
    },
    ExternalUri(String),
}

/// Interactive hyperlink extracted from a PDF page's `/Link` annotations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PdfLink {
    pub rect: Rect,
    pub target: PdfLinkTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageState {
    pub kind: PageKind,
    pub base_width: f32,
    pub base_height: f32,
    pub margins: MarginExpansion,
    /// Non-destructive manual PDF page crop (inward edge drag) in PDF points.
    #[serde(default)]
    pub crop: PageCrop,
    /// Guide pattern rendered in expanded margins around this page.
    #[serde(default = "default_page_guide")]
    pub margin_guide: PageGuide,
    /// Per-page clockwise rotation in degrees (`0`, `90`, `180`, `270`).
    #[serde(default)]
    pub rotation_deg: u16,
    /// True for Obsidian-style inter-page Markdown note cards that auto-size height as you type
    /// and expand their note text box synchronously with Left/Right/Top/Bottom page margin drags.
    #[serde(default)]
    pub is_dynamic_note: bool,
    /// Minimum height floor (PDF points) for a dynamic note page (starts at 1-line height `56pt`).
    #[serde(default)]
    pub note_min_height: f32,
    pub scanned: bool,
    pub needs_invisible_ocr_layer: bool,
    pub ocr_words: Vec<OcrWord>,
    pub fields: Vec<FillableField>,
    #[serde(default)]
    pub detected_images: Vec<DetectedImage>,
    #[serde(default)]
    pub placed_images: Vec<PlacedImage>,
    #[serde(default)]
    pub links: Vec<PdfLink>,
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
            crop: PageCrop::ZERO,
            margin_guide: PageGuide::Blank,
            rotation_deg: 0,
            is_dynamic_note: false,
            note_min_height: 0.0,
            scanned: false,
            needs_invisible_ocr_layer: false,
            ocr_words: Vec::new(),
            fields: Vec::new(),
            detected_images: Vec::new(),
            placed_images: Vec::new(),
            links: Vec::new(),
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
            crop: PageCrop::ZERO,
            margin_guide: guide,
            rotation_deg: 0,
            is_dynamic_note: false,
            note_min_height: 0.0,
            scanned: true,
            needs_invisible_ocr_layer: false,
            ocr_words: Vec::new(),
            fields: Vec::new(),
            detected_images: Vec::new(),
            placed_images: Vec::new(),
            links: Vec::new(),
            strokes: Vec::new(),
            shapes: Vec::new(),
        }
    }

    /// Creates a compact (~1 line tall) Obsidian-style Markdown note page that grows dynamically
    /// as the user types and expands its note box alongside any manual margin drag.
    pub fn new_dynamic_note(width: f32, guide: PageGuide) -> Self {
        const INITIAL_NOTE_H: f32 = 54.0;
        let mut pg = Self::new_blank(width, INITIAL_NOTE_H, guide);
        pg.is_dynamic_note = true;
        pg.note_min_height = INITIAL_NOTE_H;
        pg
    }

    /// Interior text-box rectangle for a dynamic Obsidian note page, spanning the FULL page canvas
    /// including any user-dragged Left/Right/Top/Bottom margin expansions.
    pub fn dynamic_note_field_rect(&self) -> Rect {
        let pad_x = 28.0_f32;
        let pad_y = 14.0_f32;
        let total = self.total_rect();
        let left = total.x + pad_x;
        let top = total.y + pad_y;
        let right = (total.right() - pad_x).max(left + 60.0);
        let bottom = (total.bottom() - pad_y).max(top + 24.0);
        Rect::from_ltrb(left, top, right, bottom)
    }

    /// Dynamically sizes a note page's height to fit its Markdown content (starting from ~1 line
    /// and expanding smoothly as lines wrap or newlines are added) and keeps its primary note
    /// text box stretched cleanly to match the full page + margin expansions.
    pub fn sync_dynamic_note_layout(&mut self) {
        if !self.is_dynamic_note {
            return;
        }
        let pad_x = 28.0_f32;
        let pad_y = 14.0_f32;
        let min_h = if self.note_min_height > 20.0 {
            self.note_min_height
        } else {
            54.0
        };
        let avail_w = (self.total_width() - pad_x * 2.0).max(80.0);
        if let Some(note_field) = self.fields.iter().find(|f| !f.deleted) {
            let body_pt = note_field
                .font_hint
                .as_ref()
                .map(|h| h.size_pt)
                .unwrap_or(12.5)
                .clamp(10.0, 28.0);
            let mut total_text_h = 0.0_f32;
            let raw = note_field.value.as_str();
            for line in raw.split('\n') {
                let scale = if line.starts_with("# ") {
                    1.45_f32
                } else if line.starts_with("## ") {
                    1.28_f32
                } else if line.starts_with("### ") {
                    1.15_f32
                } else {
                    1.0_f32
                };
                let line_pt = body_pt * scale;
                let line_h = line_pt * 1.48;
                let char_w = (line_pt * 0.56).max(4.0);
                let chars_per_row = ((avail_w / char_w).floor() as usize).max(1);
                let ch_len = line.chars().count();
                let visual_rows = if ch_len == 0 {
                    1
                } else {
                    (ch_len + chars_per_row - 1) / chars_per_row
                };
                total_text_h += visual_rows as f32 * line_h;
                if line.starts_with("# ") {
                    total_text_h += 6.0;
                }
            }
            let needed_content_h = (total_text_h + pad_y * 2.0 + 4.0).max(min_h);
            self.base_height = needed_content_h.max(54.0);
        }
        let target_rect = self.dynamic_note_field_rect();
        if let Some(note_field) = self.fields.iter_mut().find(|f| !f.deleted) {
            note_field.rect = target_rect;
        }
    }

    /// Returns the interactive PDF hyperlink under `pt` (page coordinates), if any.
    pub fn link_at(&self, pt: crate::model::Point) -> Option<&PdfLink> {
        self.links.iter().find(|l| l.rect.inflate(1.5).contains_point(pt))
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

    /// Visible PDF rectangle after applying non-destructive `PageCrop` (in page coordinates).
    #[inline]
    pub fn visible_pdf_rect(&self) -> Rect {
        let ew = self.effective_base_width();
        let eh = self.effective_base_height();
        let x0 = self.crop.left.clamp(0.0, ew);
        let y0 = self.crop.top.clamp(0.0, eh);
        let x1 = (ew - self.crop.right).clamp(x0 + 1.0, ew.max(x0 + 1.0));
        let y1 = (eh - self.crop.bottom).clamp(y0 + 1.0, eh.max(y0 + 1.0));
        Rect::from_ltrb(x0, y0, x1, y1)
    }

    #[inline]
    pub fn visible_pdf_width(&self) -> f32 {
        self.visible_pdf_rect().w
    }

    #[inline]
    pub fn visible_pdf_height(&self) -> f32 {
        self.visible_pdf_rect().h
    }

    /// Normalized `[u0, v0, u1, v1]` crop rectangle in `[0.0..=1.0]` relative to effective base dimensions,
    /// or `None` when the page is uncropped.
    #[inline]
    pub fn crop_uv(&self) -> Option<[f32; 4]> {
        if self.crop.is_zero() {
            return None;
        }
        let ew = self.effective_base_width().max(1.0);
        let eh = self.effective_base_height().max(1.0);
        let vr = self.visible_pdf_rect();
        Some([
            (vr.x / ew).clamp(0.0, 1.0),
            (vr.y / eh).clamp(0.0, 1.0),
            (vr.right() / ew).clamp(0.0, 1.0),
            (vr.bottom() / eh).clamp(0.0, 1.0),
        ])
    }

    pub fn total_width(&self) -> f32 {
        self.visible_pdf_width() + self.margins.left + self.margins.right
    }

    pub fn total_height(&self) -> f32 {
        self.visible_pdf_height() + self.margins.top + self.margins.bottom
    }

    pub fn total_rect(&self) -> Rect {
        let vr = self.visible_pdf_rect();
        Rect::new(
            vr.x - self.margins.left,
            vr.y - self.margins.top,
            vr.w + self.margins.left + self.margins.right,
            vr.h + self.margins.top + self.margins.bottom,
        )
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
        let vr = self.visible_pdf_rect();
        let mut m = self.margins;
        let mut changed = false;

        if rect.x < vr.x - m.left {
            m.left = (vr.x - rect.x + padding).max(0.0);
            changed = true;
        }
        if rect.y < vr.y - m.top {
            m.top = (vr.y - rect.y + padding).max(0.0);
            changed = true;
        }
        if rect.right() > vr.right() + m.right {
            m.right = (rect.right() - vr.right() + padding).max(0.0);
            changed = true;
        }
        if rect.bottom() > vr.bottom() + m.bottom {
            m.bottom = (rect.bottom() - vr.bottom() + padding).max(0.0);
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
