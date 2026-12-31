//! Pure-Rust Visual Pixel Diff & Word-Level Text Diff Engine for PDF comparison (#18).

use std::path::PathBuf;
use std::sync::Arc;

use crate::engine::pdf::{PdfEngine, PdfiumEngine};
use crate::model::{Document, OcrWord, PageKind, Rect};

const MAX_CACHED_VISUAL_DIFFS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffViewMode {
    SideBySide,
    Overlay,
    TextDiff,
}

impl DiffViewMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SideBySide => "Side-by-Side",
            Self::Overlay => "Overlay",
            Self::TextDiff => "Text Diff",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffChangeKind {
    Removed,
    Added,
    Changed,
}

/// Clustered normalized change box (`[0..1]` coordinates on the diff canvas) so even
/// small 1-word or 1-symbol edits stand out clearly in both Side-by-Side and Overlay views.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffChangeBox {
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    pub kind: DiffChangeKind,
}

/// Cached visual pixel comparison between Left (`A`) and Right (`B`) pages.
#[derive(Debug, Clone)]
pub struct VisualPageDiff {
    pub width: u32,
    pub height: u32,
    /// Left page rendered RGBA (trimmed/aligned to `width x height`).
    pub left_rgba: Vec<u8>,
    /// Right page rendered RGBA (trimmed/aligned to `width x height`).
    pub right_rgba: Vec<u8>,
    /// Composited overlay RGBA: dimmed unchanged content + crisp red (removed) & green (added).
    pub overlay_rgba: Vec<u8>,
    pub change_boxes: Vec<DiffChangeBox>,
    pub removed_pixels: usize,
    pub added_pixels: usize,
    pub changed_pixels: usize,
}

impl VisualPageDiff {
    pub fn has_changes(&self) -> bool {
        self.removed_pixels + self.added_pixels + self.changed_pixels > 0
    }
}

/// Word-level text diff results for a single page pair `(A, B)`.
#[derive(Debug, Clone, Default)]
pub struct PageTextDiff {
    pub page_index: usize,
    pub removed_rects: Vec<Rect>,
    pub added_rects: Vec<Rect>,
    pub removed_words: Vec<String>,
    pub added_words: Vec<String>,
}

impl PageTextDiff {
    pub fn has_changes(&self) -> bool {
        !self.removed_words.is_empty() || !self.added_words.is_empty()
    }
}

/// Active PDF Diff session holding the compared document `B`, word diffs, and bounded visual diff cache.
pub struct DiffSession {
    pub other_doc: Document,
    pub other_engine: Arc<PdfiumEngine>,
    pub other_path: PathBuf,
    pub other_name: String,
    pub view_mode: DiffViewMode,
    pub page_index: usize,
    pub page_count: usize,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub text_diffs: Vec<PageTextDiff>,
    pub changed_pages: Vec<usize>,
    /// Bounded LRU visual diff cache (max 4 pages; cleared immediately on `:diffoff` / close).
    visual_cache: Vec<(usize, VisualPageDiff)>,
}

impl DiffSession {
    pub fn new(
        left_doc: &Document,
        left_engine: Option<&PdfiumEngine>,
        other_doc: Document,
        other_engine: Arc<PdfiumEngine>,
        other_path: PathBuf,
    ) -> Self {
        let other_name = other_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("other.pdf")
            .to_string();
        let page_count = left_doc.page_count().max(other_doc.page_count()).max(1);

        let mut text_diffs = Vec::with_capacity(page_count);
        let mut changed_pages = Vec::new();
        for p in 0..page_count {
            let lw = extract_page_words(left_doc, left_engine, p);
            let rw = extract_page_words(&other_doc, Some(&other_engine), p);
            let td = compute_word_text_diff(p, &lw, &rw);
            if td.has_changes() {
                changed_pages.push(p);
            }
            text_diffs.push(td);
        }

        Self {
            other_doc,
            other_engine,
            other_path,
            other_name,
            view_mode: DiffViewMode::SideBySide,
            page_index: changed_pages.first().copied().unwrap_or(0),
            page_count,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            text_diffs,
            changed_pages,
            visual_cache: Vec::new(),
        }
    }

    pub fn total_added(&self) -> usize {
        self.text_diffs.iter().map(|d| d.added_words.len()).sum()
    }

    pub fn total_removed(&self) -> usize {
        self.text_diffs.iter().map(|d| d.removed_words.len()).sum()
    }

    /// Returns `(1-based position in changed_pages, total changed pages)` for toolbar display.
    pub fn changed_position(&self) -> (usize, usize) {
        let total = self.changed_pages.len();
        if total == 0 {
            return (0, 0);
        }
        let pos = self
            .changed_pages
            .iter()
            .position(|&p| p == self.page_index)
            .map(|i| i + 1)
            .unwrap_or(0);
        (pos, total)
    }

    pub fn jump_next_change(&mut self) -> bool {
        if self.changed_pages.is_empty() {
            if self.page_index + 1 < self.page_count {
                self.page_index += 1;
                return true;
            }
            return false;
        }
        if let Some(&next_p) = self.changed_pages.iter().find(|&&p| p > self.page_index) {
            self.page_index = next_p;
        } else {
            self.page_index = self.changed_pages[0];
        }
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        true
    }

    pub fn jump_prev_change(&mut self) -> bool {
        if self.changed_pages.is_empty() {
            if self.page_index > 0 {
                self.page_index -= 1;
                return true;
            }
            return false;
        }
        if let Some(&prev_p) = self
            .changed_pages
            .iter()
            .rev()
            .find(|&&p| p < self.page_index)
        {
            self.page_index = prev_p;
        } else {
            self.page_index = *self.changed_pages.last().unwrap();
        }
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        true
    }

    pub fn current_text_diff(&self) -> Option<&PageTextDiff> {
        self.text_diffs.get(self.page_index)
    }

    pub fn get_cached_visual(&self, page_index: usize) -> Option<&VisualPageDiff> {
        self.visual_cache
            .iter()
            .find(|(p, _)| *p == page_index)
            .map(|(_, d)| d)
    }

    /// Ensures the visual pixel diff for `page_index` is rendered and cached (bounded to 4 pages).
    pub fn ensure_visual_diff(
        &mut self,
        left_doc: &Document,
        left_engine: Option<&PdfiumEngine>,
        page_index: usize,
        dpi: f32,
    ) -> Option<&VisualPageDiff> {
        if let Some(pos) = self.visual_cache.iter().position(|(p, _)| *p == page_index) {
            let item = self.visual_cache.remove(pos);
            self.visual_cache.push(item);
            return self.visual_cache.last().map(|(_, d)| d);
        }

        let (lw, lh, l_rgba) = render_doc_page_rgba(left_doc, left_engine, page_index, dpi);
        let (rw, rh, r_rgba) =
            render_doc_page_rgba(&self.other_doc, Some(&self.other_engine), page_index, dpi);
        let diff = compute_visual_pixel_diff(&l_rgba, lw, lh, &r_rgba, rw, rh);
        if diff.has_changes() && !self.changed_pages.contains(&page_index) {
            self.changed_pages.push(page_index);
            self.changed_pages.sort_unstable();
        }
        if self.visual_cache.len() >= MAX_CACHED_VISUAL_DIFFS {
            self.visual_cache.remove(0);
        }
        self.visual_cache.push((page_index, diff));
        self.visual_cache.last().map(|(_, d)| d)
    }

    pub fn clear_caches(&mut self) {
        self.visual_cache.clear();
        self.visual_cache.shrink_to_fit();
    }
}

fn render_doc_page_rgba(
    doc: &Document,
    engine: Option<&PdfiumEngine>,
    page_index: usize,
    dpi: f32,
) -> (u32, u32, Vec<u8>) {
    if let Some(pg) = doc.pages.get(page_index) {
        if let PageKind::Original { orig_page_index } = pg.kind {
            if let Some(eng) = engine {
                if let Ok(img) = eng.render_page(orig_page_index, dpi) {
                    return (img.width, img.height, img.rgba);
                }
            }
        }
        let scale = dpi / 72.0;
        let w = (pg.total_width() * scale).round().clamp(16.0, 2400.0) as u32;
        let h = (pg.total_height() * scale).round().clamp(16.0, 3200.0) as u32;
        return (w, h, vec![255u8; (w as usize) * (h as usize) * 4]);
    }
    // Missing page (e.g. document B has more pages than A): subtle blank placeholder
    let w = (595.0 * dpi / 72.0).round() as u32;
    let h = (842.0 * dpi / 72.0).round() as u32;
    (w, h, vec![248u8; (w as usize) * (h as usize) * 4])
}

/// Computes exact RGBA pixel deltas + clustered change-region indicator boxes.
/// - Removed (darker/ink only on left): crisp red `(218, 48, 56)`
/// - Added (darker/ink only on right): crisp green `(30, 174, 84)`
/// - Changed (ink in both, color/shape changed): vivid orange-magenta `(214, 92, 42)`
/// - Unchanged: softly dimmed neutral luminance so deltas pop immediately.
pub fn compute_visual_pixel_diff(
    left_rgba: &[u8],
    lw: u32,
    lh: u32,
    right_rgba: &[u8],
    rw: u32,
    rh: u32,
) -> VisualPageDiff {
    let w = lw.max(rw).max(1);
    let h = lh.max(rh).max(1);
    let npix = (w as usize) * (h as usize);

    let mut l_pad = vec![255u8; npix * 4];
    let mut r_pad = vec![255u8; npix * 4];
    blit_rgba_padded(left_rgba, lw, lh, &mut l_pad, w, h);
    blit_rgba_padded(right_rgba, rw, rh, &mut r_pad, w, h);

    let mut overlay = vec![255u8; npix * 4];
    let cell = 16usize;
    let gx = ((w as usize) + cell - 1) / cell;
    let gy = ((h as usize) + cell - 1) / cell;
    // Per-cell counters: (removed, added, changed)
    let mut grid = vec![(0u16, 0u16, 0u16); gx * gy];

    let mut removed_pixels = 0usize;
    let mut added_pixels = 0usize;
    let mut changed_pixels = 0usize;

    for y in 0..h as usize {
        let cy = y / cell;
        let row_off = y * (w as usize);
        for x in 0..w as usize {
            let idx = (row_off + x) * 4;
            let lr = l_pad[idx] as i32;
            let lg = l_pad[idx + 1] as i32;
            let lb = l_pad[idx + 2] as i32;
            let rr = r_pad[idx] as i32;
            let rg = r_pad[idx + 1] as i32;
            let rb = r_pad[idx + 2] as i32;

            let dr = (lr - rr).abs();
            let dg = (lg - rg).abs();
            let db = (lb - rb).abs();
            let max_d = dr.max(dg).max(db);

            if max_d < 22 {
                // Unchanged: soft neutral dimmed tone (blend toward light neutral 244)
                let lum = (77 * lr + 150 * lg + 29 * lb) >> 8;
                let dim = ((lum * 55 + 245 * 45) / 100).clamp(0, 255) as u8;
                overlay[idx] = dim;
                overlay[idx + 1] = dim;
                overlay[idx + 2] = dim;
                overlay[idx + 3] = 255;
            } else {
                let l_lum = (77 * lr + 150 * lg + 29 * lb) >> 8;
                let r_lum = (77 * rr + 150 * rg + 29 * rb) >> 8;
                let gidx = cy * gx + (x / cell);
                if l_lum + 18 < r_lum {
                    // Darker on Left -> Removed content (crisp Red)
                    overlay[idx] = 220;
                    overlay[idx + 1] = 46;
                    overlay[idx + 2] = 56;
                    overlay[idx + 3] = 255;
                    removed_pixels += 1;
                    grid[gidx].0 = grid[gidx].0.saturating_add(1);
                } else if r_lum + 18 < l_lum {
                    // Darker on Right -> Added content (crisp Green)
                    overlay[idx] = 28;
                    overlay[idx + 1] = 172;
                    overlay[idx + 2] = 82;
                    overlay[idx + 3] = 255;
                    added_pixels += 1;
                    grid[gidx].1 = grid[gidx].1.saturating_add(1);
                } else {
                    // Hue/color shift at similar luminance
                    overlay[idx] = 216;
                    overlay[idx + 1] = 104;
                    overlay[idx + 2] = 36;
                    overlay[idx + 3] = 255;
                    changed_pixels += 1;
                    grid[gidx].2 = grid[gidx].2.saturating_add(1);
                }
            }
        }
    }

    // Connected-component clustering over active 16x16 grid cells (8-connected)
    let mut visited = vec![false; gx * gy];
    let mut boxes = Vec::new();
    let mut stack = Vec::new();

    for sy in 0..gy {
        for sx in 0..gx {
            let start = sy * gx + sx;
            if visited[start] {
                continue;
            }
            let (rc, ac, cc) = grid[start];
            if (rc as u32 + ac as u32 + cc as u32) < 3 {
                continue;
            }
            visited[start] = true;
            stack.push((sx, sy));
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (sx, sx, sy, sy);
            let (mut sum_r, mut sum_a, mut sum_c) = (0u32, 0u32, 0u32);

            while let Some((cx, cy)) = stack.pop() {
                let c = grid[cy * gx + cx];
                sum_r += c.0 as u32;
                sum_a += c.1 as u32;
                sum_c += c.2 as u32;
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                    let nx = cx as i32 + dx;
                    let ny = cy as i32 + dy;
                    if nx >= 0 && nx < gx as i32 && ny >= 0 && ny < gy as i32 {
                        let ni = (ny as usize) * gx + (nx as usize);
                        if !visited[ni] {
                            let nc = grid[ni];
                            if (nc.0 as u32 + nc.1 as u32 + nc.2 as u32) >= 2 {
                                visited[ni] = true;
                                stack.push((nx as usize, ny as usize));
                            }
                        }
                    }
                }
            }

            let kind = if sum_r > sum_a * 2 && sum_r >= sum_c {
                DiffChangeKind::Removed
            } else if sum_a > sum_r * 2 && sum_a >= sum_c {
                DiffChangeKind::Added
            } else {
                DiffChangeKind::Changed
            };
            let pad = 4.0_f32;
            let u0 = ((min_x * cell) as f32 - pad).max(0.0) / w as f32;
            let v0 = ((min_y * cell) as f32 - pad).max(0.0) / h as f32;
            let u1 = (((max_x + 1) * cell) as f32 + pad).min(w as f32) / w as f32;
            let v1 = (((max_y + 1) * cell) as f32 + pad).min(h as f32) / h as f32;
            boxes.push(DiffChangeBox { u0, v0, u1, v1, kind });
        }
    }

    VisualPageDiff {
        width: w,
        height: h,
        left_rgba: l_pad,
        right_rgba: r_pad,
        overlay_rgba: overlay,
        change_boxes: boxes,
        removed_pixels,
        added_pixels,
        changed_pixels,
    }
}

fn blit_rgba_padded(src: &[u8], sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32) {
    let copy_w = sw.min(dw) as usize;
    let copy_h = sh.min(dh) as usize;
    if src.len() < (sw as usize) * (sh as usize) * 4 {
        return;
    }
    for y in 0..copy_h {
        let s0 = y * (sw as usize) * 4;
        let d0 = y * (dw as usize) * 4;
        dst[d0..d0 + copy_w * 4].copy_from_slice(&src[s0..s0 + copy_w * 4]);
    }
}

/// Extracts reading-order `OcrWord`s from a document page (preferring cached OCR words + filled
/// fields, falling back to PDFium digital char extraction when the page hasn't been scanned yet).
pub fn extract_page_words(
    doc: &Document,
    engine: Option<&PdfiumEngine>,
    page_index: usize,
) -> Vec<OcrWord> {
    let Some(pg) = doc.pages.get(page_index) else {
        return Vec::new();
    };
    let mut words = Vec::new();
    if !pg.ocr_words.is_empty() {
        words.extend(pg.ocr_words.iter().cloned());
    } else if let PageKind::Original { orig_page_index } = pg.kind {
        if let Some(eng) = engine {
            if let Ok(digital) = eng.extract_digital(orig_page_index) {
                words.extend(group_digital_chars_into_words(&digital.chars));
            }
        }
    }
    // Include filled/manual text field words so edited forms & notes appear in Text Diff!
    for f in &pg.fields {
        if f.deleted || f.value.trim().is_empty() {
            continue;
        }
        let tokens: Vec<&str> = f.value.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let step_w = (f.rect.w / tokens.len() as f32).max(8.0);
        for (i, tok) in tokens.iter().enumerate() {
            words.push(OcrWord {
                text: (*tok).to_string(),
                rect: Rect::new(
                    f.rect.x + i as f32 * step_w,
                    f.rect.y,
                    step_w.min(f.rect.w),
                    f.rect.h.min(18.0),
                ),
                confidence: 100.0,
                font_size: None,
                font_name: None,
            });
        }
    }
    words
}

fn group_digital_chars_into_words(chars: &[crate::engine::pdf::DigitalChar]) -> Vec<OcrWord> {
    let mut out = Vec::new();
    let mut cur_text = String::new();
    let mut cur_rect: Option<Rect> = None;
    let mut prev_right: Option<f32> = None;
    let mut prev_y: Option<f32> = None;

    let flush = |out: &mut Vec<OcrWord>, text: &mut String, rect: &mut Option<Rect>| {
        if !text.is_empty() {
            if let Some(r) = rect.take() {
                out.push(OcrWord {
                    text: std::mem::take(text),
                    rect: r,
                    confidence: 100.0,
                    font_size: None,
                    font_name: None,
                });
            } else {
                text.clear();
            }
        }
    };

    for ch in chars {
        if ch.ch.is_whitespace() {
            flush(&mut out, &mut cur_text, &mut cur_rect);
            prev_right = None;
            prev_y = None;
            continue;
        }
        if let (Some(pr), Some(py)) = (prev_right, prev_y) {
            let fs = ch.font_size.max(7.0);
            if (ch.rect.y - py).abs() > fs * 0.65 || (ch.rect.x - pr) > fs * 0.24 || ch.rect.x < pr - fs {
                flush(&mut out, &mut cur_text, &mut cur_rect);
            }
        }
        cur_text.push(ch.ch);
        cur_rect = Some(match cur_rect {
            Some(acc) => acc.union(&ch.rect),
            None => ch.rect,
        });
        prev_right = Some(ch.rect.right());
        prev_y = Some(ch.rect.y);
    }
    flush(&mut out, &mut cur_text, &mut cur_rect);
    out
}

/// Pure-Rust word-level Myers / LCS diff returning removed rects/words on Left and added rects/words on Right.
pub fn compute_word_text_diff(
    page_index: usize,
    left: &[OcrWord],
    right: &[OcrWord],
) -> PageTextDiff {
    let a: Vec<String> = left.iter().map(|w| normalize_diff_word(&w.text)).collect();
    let b: Vec<String> = right.iter().map(|w| normalize_diff_word(&w.text)).collect();

    // Trim common prefix & suffix first (O(N) fast path for identical/mostly-equal pages!)
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (a.len() - prefix)
        && suffix < (b.len() - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];

    let mut removed_idx = Vec::new();
    let mut added_idx = Vec::new();

    if a_mid.is_empty() && b_mid.is_empty() {
        return PageTextDiff {
            page_index,
            ..Default::default()
        };
    } else if a_mid.is_empty() {
        for j in 0..b_mid.len() {
            added_idx.push(prefix + j);
        }
    } else if b_mid.is_empty() {
        for i in 0..a_mid.len() {
            removed_idx.push(prefix + i);
        }
    } else if a_mid.len() * b_mid.len() <= 2_500_000 {
        // Exact DP LCS on trimmed middle slice
        let n = a_mid.len();
        let m = b_mid.len();
        let cols = m + 1;
        let mut dp = vec![0u32; (n + 1) * cols];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * cols + j] = if a_mid[i] == b_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < n && j < m {
            if a_mid[i] == b_mid[j] {
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                removed_idx.push(prefix + i);
                i += 1;
            } else {
                added_idx.push(prefix + j);
                j += 1;
            }
        }
        while i < n {
            removed_idx.push(prefix + i);
            i += 1;
        }
        while j < m {
            added_idx.push(prefix + j);
            j += 1;
        }
    } else {
        // Greedy Myers-style bounded lookahead fallback for gigantic pages (>1500 changed words)
        let (mut i, mut j) = (0usize, 0usize);
        while i < a_mid.len() && j < b_mid.len() {
            if a_mid[i] == b_mid[j] {
                i += 1;
                j += 1;
                continue;
            }
            let look_b = b_mid[j + 1..b_mid.len().min(j + 24)]
                .iter()
                .position(|w| *w == a_mid[i]);
            let look_a = a_mid[i + 1..a_mid.len().min(i + 24)]
                .iter()
                .position(|w| *w == b_mid[j]);
            match (look_a, look_b) {
                (Some(da), Some(db)) if da <= db => {
                    removed_idx.push(prefix + i);
                    i += 1;
                }
                (_, Some(_)) => {
                    added_idx.push(prefix + j);
                    j += 1;
                }
                (Some(_), None) => {
                    removed_idx.push(prefix + i);
                    i += 1;
                }
                (None, None) => {
                    removed_idx.push(prefix + i);
                    added_idx.push(prefix + j);
                    i += 1;
                    j += 1;
                }
            }
        }
        while i < a_mid.len() {
            removed_idx.push(prefix + i);
            i += 1;
        }
        while j < b_mid.len() {
            added_idx.push(prefix + j);
            j += 1;
        }
    }

    PageTextDiff {
        page_index,
        removed_rects: removed_idx.iter().map(|&i| left[i].rect).collect(),
        added_rects: added_idx.iter().map(|&j| right[j].rect).collect(),
        removed_words: removed_idx.iter().map(|&i| left[i].text.clone()).collect(),
        added_words: added_idx.iter().map(|&j| right[j].text.clone()).collect(),
    }
}

fn normalize_diff_word(s: &str) -> String {
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_word(text: &str, x: f32) -> OcrWord {
        OcrWord {
            text: text.into(),
            rect: Rect::new(x, 40.0, 42.0, 12.0),
            confidence: 99.0,
            font_size: Some(12.0),
            font_name: None,
        }
    }

    #[test]
    fn word_diff_detects_exact_removed_and_added_words() {
        let left = vec![
            mk_word("The", 10.0),
            mk_word("old", 50.0),
            mk_word("contract", 90.0),
            mk_word("expires", 150.0),
            mk_word("Monday.", 200.0),
        ];
        let right = vec![
            mk_word("The", 10.0),
            mk_word("revised", 50.0),
            mk_word("contract", 100.0),
            mk_word("expires", 160.0),
            mk_word("Friday", 210.0),
            mk_word("noon.", 260.0),
        ];
        let diff = compute_word_text_diff(0, &left, &right);
        assert_eq!(diff.removed_words, vec!["old", "Monday."]);
        assert_eq!(diff.added_words, vec!["revised", "Friday", "noon."]);
        assert_eq!(diff.removed_rects.len(), 2);
        assert_eq!(diff.added_rects.len(), 3);
    }

    #[test]
    fn visual_pixel_diff_highlights_removed_red_added_green_and_clusters_boxes() {
        let (w, h) = (64u32, 64u32);
        let mut left = vec![255u8; (w * h * 4) as usize];
        let mut right = vec![255u8; (w * h * 4) as usize];
        // Black square only on Left (removed) at (8..18, 8..18)
        for y in 8..18 {
            for x in 8..18 {
                let i = ((y * w + x) * 4) as usize;
                left[i] = 20;
                left[i + 1] = 20;
                left[i + 2] = 20;
            }
        }
        // Black square only on Right (added) at (40..50, 40..50)
        for y in 40..50 {
            for x in 40..50 {
                let i = ((y * w + x) * 4) as usize;
                right[i] = 20;
                right[i + 1] = 20;
                right[i + 2] = 20;
            }
        }
        let vd = compute_visual_pixel_diff(&left, w, h, &right, w, h);
        assert_eq!(vd.removed_pixels, 100);
        assert_eq!(vd.added_pixels, 100);
        assert_eq!(vd.change_boxes.len(), 2);
        assert!(vd.change_boxes.iter().any(|b| b.kind == DiffChangeKind::Removed));
        assert!(vd.change_boxes.iter().any(|b| b.kind == DiffChangeKind::Added));
        // Removed pixel in overlay is crisp red
        let ri = ((10 * w + 10) * 4) as usize;
        assert!(vd.overlay_rgba[ri] > 200 && vd.overlay_rgba[ri + 1] < 80);
        // Added pixel in overlay is crisp green
        let ai = ((42 * w + 42) * 4) as usize;
        assert!(vd.overlay_rgba[ai + 1] > 150 && vd.overlay_rgba[ai] < 60);
    }
}
