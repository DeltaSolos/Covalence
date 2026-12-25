use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_float, c_int};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use crate::engine::pdf::{DigitalPageObjects, PdfEngine, RenderedImage};
use crate::model::{
    cmp_reading_order, DetectedImage, FieldSource, FieldType, FillableField, FontFamilyHint,
    FontHint, OcrWord, Rect,
};

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovCvBox {
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovOcrWord {
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    confidence: c_float,
    text: *mut c_char,
}

#[repr(C)]
struct CovOcrScanOutput {
    h_lines: *mut CovCvBox,
    h_line_count: c_int,
    v_lines: *mut CovCvBox,
    v_line_count: c_int,
    dotted_lines: *mut CovCvBox,
    dotted_line_count: c_int,
    small_boxes: *mut CovCvBox,
    small_box_count: c_int,
    words: *mut CovOcrWord,
    word_count: c_int,
}

extern "C" {
    fn cov_ocr_scan_rgba(
        rgba: *const u8,
        width: c_int,
        height: c_int,
        dpi: c_float,
        lang: *const c_char,
        tessdata_dir: *const c_char,
        run_tesseract: c_int,
        out: *mut CovOcrScanOutput,
    ) -> c_int;
    fn cov_ocr_free_output(out: *mut CovOcrScanOutput);
    fn cov_ocr_recognize_crop(
        rgba: *const u8,
        width: c_int,
        height: c_int,
        psm: c_int,
        lang: *const c_char,
        tessdata_dir: *const c_char,
        whitelist: *const c_char,
        out_confidence: *mut c_float,
    ) -> *mut c_char;
    fn cov_ocr_free_string(s: *mut c_char);
}

#[derive(Debug, Clone)]
pub struct PageScanResult {
    pub page_index: usize,
    pub ocr_words: Vec<OcrWord>,
    pub fields: Vec<FillableField>,
    pub detected_images: Vec<DetectedImage>,
    pub is_scanned_image_page: bool,
}

/// Internal OCR & blank-field detection seam (ADR-0002).
pub trait OcrBackend: Send + Sync {
    fn scan_page(
        &self,
        page_index: usize,
        page_w: f32,
        page_h: f32,
        digital: Option<&DigitalPageObjects>,
        rendered: Option<&RenderedImage>,
    ) -> PageScanResult;
}

/// Hybrid cascade (Spec §2 & §5):
/// 1. Digital PDF fast path (AcroForm + Form XObjects + stroked & filled `FPDF_PAGEOBJ_PATH` + text runs `___`/`...`/`☐`)
/// 2. Deterministic Leptonica CV for scanned lines, dotted lines, boxes, checkboxes (line-subtracted)
/// 3. Tesseract `tessdata_fast` OCR with immediate teardown to keep idle RSS < 80 MB
/// 4. Word-aware precision filtering (rejects underlined headings, fraction bars, header rows, callout boxes)
///    and high-precision blank-after-colon inference.
#[derive(Debug, Clone)]
pub struct HybridOcrBackend {
    pub languages: String,
    pub tessdata_dir: Option<String>,
}

impl Default for HybridOcrBackend {
    fn default() -> Self {
        Self {
            languages: "eng".to_string(),
            tessdata_dir: std::env::var("TESSDATA_PREFIX").ok(),
        }
    }
}

impl HybridOcrBackend {
    pub fn new(languages: impl Into<String>, tessdata_dir: Option<String>) -> Self {
        Self {
            languages: languages.into(),
            tessdata_dir,
        }
    }

    /// Runs dedicated crop OCR without line subtraction (ideal for handwritten ink & math snippets).
    /// `psm`: 6 = SINGLE_BLOCK, 7 = SINGLE_LINE, 8 = SINGLE_WORD, 10 = SINGLE_CHAR, 11 = SPARSE_TEXT.
    pub fn recognize_crop(
        &self,
        rgba: &[u8],
        width: u32,
        height: u32,
        psm: i32,
        whitelist: Option<&str>,
    ) -> (String, f32) {
        if width == 0 || height == 0 || rgba.len() < (width as usize * height as usize * 4) {
            return (String::new(), 0.0);
        }
        let c_lang = CString::new(self.languages.as_str())
            .unwrap_or_else(|_| CString::new("eng").unwrap());
        let c_dir = self
            .tessdata_dir
            .as_deref()
            .and_then(|d| CString::new(d).ok());
        let c_wl = whitelist.and_then(|w| CString::new(w).ok());
        let mut conf: c_float = 0.0;
        let ptr = unsafe {
            cov_ocr_recognize_crop(
                rgba.as_ptr(),
                width as c_int,
                height as c_int,
                psm as c_int,
                c_lang.as_ptr(),
                c_dir.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                c_wl.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                &mut conf,
            )
        };
        if ptr.is_null() {
            return (String::new(), 0.0);
        }
        let text = unsafe { CStr::from_ptr(ptr).to_string_lossy().trim().to_string() };
        unsafe { cov_ocr_free_string(ptr) };
        (text, conf)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateOrigin {
    AcroForm,
    TextBlankRun,
    PathLine,
    PathBox,
    ShadedBox,
    TableGrid,
    ColonInfer,
    CvLine,
    CvBox,
}

#[derive(Debug, Clone)]
struct FieldCandidate {
    field: FillableField,
    origin: CandidateOrigin,
    /// Optional row index inside a multi-row table grid (for header-row detection).
    table_row: Option<(usize, usize)>,
}

impl OcrBackend for HybridOcrBackend {
    fn scan_page(
        &self,
        page_index: usize,
        page_w: f32,
        page_h: f32,
        digital: Option<&DigitalPageObjects>,
        rendered: Option<&RenderedImage>,
    ) -> PageScanResult {
        let mut words: Vec<OcrWord> = Vec::new();
        let mut candidates: Vec<FieldCandidate> = Vec::new();
        let mut is_scanned_image_page = false;

        // Stage 1: Digital PDF fast path
        let has_digital_text = digital.map_or(false, |d| d.chars.len() >= 8);
        let has_large_image = digital.map_or(false, |d| d.has_large_image);
        if let Some(dig) = digital {
            let (dig_words, text_fields) = extract_digital_words_and_runs(page_index, dig);
            words.extend(dig_words);
            for f in text_fields {
                candidates.push(FieldCandidate {
                    field: f,
                    origin: CandidateOrigin::TextBlankRun,
                    table_row: None,
                });
            }

            let path_cands = extract_digital_path_fields(page_index, page_w, page_h, dig);
            candidates.extend(path_cands);

            // AcroForm widget annotations (FPDF_ANNOT_WIDGET == 20)
            for annot in &dig.annots {
                if annot.subtype == 20 && annot.rect.w >= 6.0 && annot.rect.h >= 6.0 {
                    let ftype = if annot.rect.w <= 24.0
                        && annot.rect.h <= 24.0
                        && (annot.rect.w / annot.rect.h - 1.0).abs() < 0.35
                    {
                        FieldType::Checkbox
                    } else if annot.rect.h >= 34.0 {
                        FieldType::MultiLineText
                    } else {
                        FieldType::SingleLineText
                    };
                    candidates.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            annot.rect,
                            ftype,
                            FieldSource::DetectedDigital,
                        ),
                        origin: CandidateOrigin::AcroForm,
                        table_row: None,
                    });
                }
            }
        }

        // Stage 2 & 3: Leptonica CV + Tesseract when scanned, image-backed, or no digital fields
        if let Some(img) = rendered {
            let run_tess = !has_digital_text;
            let need_cv = !has_digital_text || has_large_image || candidates.is_empty();
            if need_cv {
                let (cv_words, cv_cands) = run_leptonica_tesseract(
                    page_index,
                    img,
                    &self.languages,
                    self.tessdata_dir.as_deref(),
                    run_tess,
                );
                if run_tess && !cv_words.is_empty() {
                    is_scanned_image_page = true;
                    words = cv_words;
                }
                candidates.extend(cv_cands);
            }
        }

        // Stage 4: Extract detected embedded images/figures (with captions) & filter fields inside figures
        let detected_images = digital
            .map(|dig| extract_detected_images(page_index, page_w, page_h, dig, &words))
            .unwrap_or_default();

        // Word-aware precision filtering & trimming (eliminates underlined headings,
        // fraction bars, decorative header/footer rules, table header rows, text callout boxes,
        // and false-positive lines/boxes inside embedded photos/diagrams)
        let mut filtered =
            filter_and_refine_candidates(candidates, &words, &detected_images, page_w, page_h);

        // Stage 4b: High-precision blank-after-colon inference (e.g., `Name:      Date:      `)
        let inferred =
            infer_colon_label_fields(page_index, &words, &filtered, &detected_images, page_w, page_h);
        filtered.extend(inferred);

        // Stage 4c: Prevent stacked ruled lines from overlapping vertically
        resolve_stacked_line_overlaps(&mut filtered);

        // Stage 5: Priority deduplication, reading-order sort, and label/prompt attachment
        let mut deduped = deduplicate_candidates(filtered);
        deduped.sort_by(cmp_reading_order);
        attach_labels_and_prompts(&mut deduped, &words);

        PageScanResult {
            page_index,
            ocr_words: words,
            fields: deduped,
            detected_images,
            is_scanned_image_page,
        }
    }
}

fn is_checkbox_font_glyph(ch: char, font_name: &str) -> bool {
    if matches!(
        ch,
        '☐' | '□' | '▢' | '◻' | '⬜' | '◯' | '\u{274F}' | '\u{2750}' | '\u{2751}' | '\u{2752}'
    ) {
        return true;
    }
    let low = font_name.to_ascii_lowercase();
    if low.contains("zapfdingbats") || low.contains("dingbat") {
        return matches!(ch, 'o' | 'p' | 'q' | 'n' | 'r' | 's');
    }
    if low.contains("wingding") || low.contains("webding") {
        return matches!(ch, 'o' | 'q' | '\u{00A8}' | '\u{F06F}' | '\u{F0A8}' | '\u{F071}');
    }
    false
}

fn is_blank_char(ch: char) -> bool {
    matches!(ch, '_' | '.' | '…' | '·')
}

/// Groups digital PDF characters into words and detects inline blank runs (`___`, `....`,
/// spaced `_ _ _ _`, bracketed `[     ]`, and Unicode/Dingbats checkbox glyphs).
fn extract_digital_words_and_runs(
    page_index: usize,
    dig: &DigitalPageObjects,
) -> (Vec<OcrWord>, Vec<FillableField>) {
    let mut words: Vec<OcrWord> = Vec::new();
    let mut blank_fields: Vec<FillableField> = Vec::new();

    if dig.chars.is_empty() {
        return (words, blank_fields);
    }

    struct CharSpan {
        ch: char,
        rect: Rect,
    }

    let mut cur_chars: Vec<CharSpan> = Vec::new();
    let mut cur_font_sz = 0.0_f32;
    let mut cur_font_name = String::new();
    let mut prev_right = 0.0_f32;
    let mut prev_mid_y = 0.0_f32;

    let flush_word = |spans: &mut Vec<CharSpan>,
                      fsz: f32,
                      fname: &str,
                      words: &mut Vec<OcrWord>,
                      blank_fields: &mut Vec<FillableField>| {
        if spans.is_empty() {
            return;
        }
        let full_text: String = spans.iter().map(|s| s.ch).collect();
        let trimmed = full_text.trim();
        if trimmed.is_empty() {
            spans.clear();
            return;
        }
        let mut full_rect = spans[0].rect;
        for s in &spans[1..] {
            full_rect = full_rect.union(&s.rect);
        }

        // Single-char or bracket checkbox glyphs
        if (spans.len() == 1 && is_checkbox_font_glyph(spans[0].ch, fname))
            || trimmed == "[]"
            || trimmed == "[ ]"
        {
            let side = full_rect.h.max(9.0).min(18.0);
            blank_fields.push(FillableField::new(
                page_index,
                Rect::new(full_rect.x, full_rect.y, side, side),
                FieldType::Checkbox,
                FieldSource::DetectedDigital,
            ));
            spans.clear();
            return;
        }

        // Pure blank run (underscores / dots)
        if is_blank_run(trimmed) && full_rect.w >= 26.0 {
            let h = (fsz * 1.35).clamp(14.0, 22.0);
            let field_rect = Rect::new(full_rect.x, (full_rect.bottom() - h + 2.0).max(0.0), full_rect.w, h);
            blank_fields.push(FillableField::new(
                page_index,
                field_rect,
                FieldType::SingleLineText,
                FieldSource::DetectedDigital,
            ));
            spans.clear();
            return;
        }

        // Split trailing run of >= 4 dots or >= 3 underscores attached to a label (e.g. "Answer:......" or "Name:____")
        let trailing_blanks = spans
            .iter()
            .rev()
            .take_while(|s| is_blank_char(s.ch))
            .count();
        let split_idx = spans.len().saturating_sub(trailing_blanks);
        if split_idx > 0 && trailing_blanks >= 3 {
            let tail_slice = &spans[split_idx..];
            let tail_text: String = tail_slice.iter().map(|s| s.ch).collect();
            let mut tail_rect = tail_slice[0].rect;
            for s in &tail_slice[1..] {
                tail_rect = tail_rect.union(&s.rect);
            }
            if is_blank_run(&tail_text) && tail_rect.w >= 24.0 {
                let head_slice = &spans[..split_idx];
                let head_text: String = head_slice.iter().map(|s| s.ch).collect();
                let mut head_rect = head_slice[0].rect;
                for s in &head_slice[1..] {
                    head_rect = head_rect.union(&s.rect);
                }
                if !head_text.trim().is_empty() {
                    words.push(OcrWord {
                        text: head_text.trim().to_string(),
                        rect: head_rect,
                        confidence: 100.0,
                        font_size: if fsz > 1.0 { Some(fsz) } else { None },
                        font_name: if fname.is_empty() {
                            None
                        } else {
                            Some(fname.to_string())
                        },
                    });
                }
                let h = (fsz * 1.35).clamp(14.0, 22.0);
                blank_fields.push(FillableField::new(
                    page_index,
                    Rect::new(tail_rect.x, (tail_rect.bottom() - h + 2.0).max(0.0), tail_rect.w, h),
                    FieldType::SingleLineText,
                    FieldSource::DetectedDigital,
                ));
                spans.clear();
                return;
            }
        }

        words.push(OcrWord {
            text: trimmed.to_string(),
            rect: full_rect,
            confidence: 100.0,
            font_size: if fsz > 1.0 { Some(fsz) } else { None },
            font_name: if fname.is_empty() {
                None
            } else {
                Some(fname.to_string())
            },
        });
        spans.clear();
    };

    for ch_obj in &dig.chars {
        let ch = ch_obj.ch;
        if ch.is_whitespace() || ch.is_control() {
            flush_word(
                &mut cur_chars,
                cur_font_sz,
                &cur_font_name,
                &mut words,
                &mut blank_fields,
            );
            continue;
        }
        // Standalone checkbox glyph immediately flushes surrounding text
        if is_checkbox_font_glyph(ch, &ch_obj.font_name) {
            flush_word(
                &mut cur_chars,
                cur_font_sz,
                &cur_font_name,
                &mut words,
                &mut blank_fields,
            );
            let side = ch_obj.rect.h.max(ch_obj.rect.w).clamp(9.0, 18.0);
            blank_fields.push(FillableField::new(
                page_index,
                Rect::new(ch_obj.rect.x, ch_obj.rect.y, side, side),
                FieldType::Checkbox,
                FieldSource::DetectedDigital,
            ));
            continue;
        }

        let mid_y = ch_obj.rect.y + ch_obj.rect.h * 0.5;
        let same_line =
            !cur_chars.is_empty() && (mid_y - prev_mid_y).abs() <= ch_obj.font_size.max(8.0) * 0.7;
        let gap = ch_obj.rect.x - prev_right;
        let ch_is_blank = is_blank_char(ch);
        let cur_is_blank = !cur_chars.is_empty() && cur_chars.iter().all(|s| is_blank_char(s.ch));
        let switching_blank = !cur_chars.is_empty()
            && (ch_is_blank != cur_is_blank)
            && (cur_is_blank || ch == '_');

        if !cur_chars.is_empty()
            && (!same_line
                || gap > ch_obj.font_size.max(8.0) * 0.42
                || gap < -ch_obj.font_size.max(8.0) * 0.5
                || switching_blank)
        {
            flush_word(
                &mut cur_chars,
                cur_font_sz,
                &cur_font_name,
                &mut words,
                &mut blank_fields,
            );
        }

        cur_chars.push(CharSpan {
            ch,
            rect: ch_obj.rect,
        });
        cur_font_sz = ch_obj.font_size;
        if !ch_obj.font_name.is_empty() {
            cur_font_name = ch_obj.font_name.clone();
        }
        prev_right = ch_obj.rect.right();
        prev_mid_y = mid_y;
    }

    flush_word(
        &mut cur_chars,
        cur_font_sz,
        &cur_font_name,
        &mut words,
        &mut blank_fields,
    );

    // Merge spaced blank punctuation runs (e.g. "_ _ _ _ _" or ". . . . . .")
    merge_spaced_blank_runs(page_index, &mut words, &mut blank_fields);

    // Detect wide empty bracketed blanks: `(        )` or `[        ]`
    detect_bracketed_blanks(page_index, &words, &mut blank_fields);

    (words, blank_fields)
}

fn is_blank_run(s: &str) -> bool {
    let n = s.chars().count();
    let underscores = s.chars().filter(|&c| c == '_').count();
    if underscores >= 3 && underscores * 10 >= n * 8 {
        return true;
    }
    if n < 4 {
        return false;
    }
    let dots = s.chars().filter(|&c| c == '.' || c == '…' || c == '·').count();
    dots * 10 >= n * 8
}

fn is_blank_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| matches!(c, '_' | '.' | '…' | '·'))
}

fn merge_spaced_blank_runs(
    page_index: usize,
    words: &mut Vec<OcrWord>,
    blank_fields: &mut Vec<FillableField>,
) {
    if words.len() < 3 {
        return;
    }
    let mut remove = vec![false; words.len()];
    let mut i = 0;
    while i < words.len() {
        if !is_blank_token(&words[i].text) {
            i += 1;
            continue;
        }
        let mut end = i;
        let mut rect = words[i].rect;
        let mut char_count = words[i].text.chars().count();
        let fsz = words[i].font_size.unwrap_or(11.0).max(8.0);
        while end + 1 < words.len() {
            let next = &words[end + 1];
            if !is_blank_token(&next.text) {
                break;
            }
            let same_row = (next.rect.center().y - rect.center().y).abs() <= fsz * 0.6;
            let gap = next.rect.x - rect.right();
            if same_row && gap >= -2.0 && gap <= fsz * 1.6 {
                rect = rect.union(&next.rect);
                char_count += next.text.chars().count();
                end += 1;
            } else {
                break;
            }
        }
        if end > i && char_count >= 4 && rect.w >= 26.0 {
            for r in &mut remove[i..=end] {
                *r = true;
            }
            let h = (fsz * 1.35).clamp(14.0, 22.0);
            blank_fields.push(FillableField::new(
                page_index,
                Rect::new(rect.x, (rect.bottom() - h + 2.0).max(0.0), rect.w, h),
                FieldType::SingleLineText,
                FieldSource::DetectedDigital,
            ));
        }
        i = end + 1;
    }
    if remove.iter().any(|&r| r) {
        let mut idx = 0;
        words.retain(|_| {
            let keep = !remove[idx];
            idx += 1;
            keep
        });
    }
}

/// Strictly transitive helper to sort word references into visual reading lines (top-to-bottom,
/// then left-to-right within each row band). Never violates Rust `sort_by` total-order invariants.
fn sort_words_reading_order<'a>(words: &mut [&'a OcrWord], band_pt: f32) {
    words.sort_by(|a, b| a.rect.center().y.total_cmp(&b.rect.center().y));
    let mut start = 0;
    while start < words.len() {
        let base_y = words[start].rect.center().y;
        let mut end = start + 1;
        while end < words.len() && (words[end].rect.center().y - base_y).abs() <= band_pt {
            end += 1;
        }
        words[start..end].sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
        start = end;
    }
}

fn detect_bracketed_blanks(
    page_index: usize,
    words: &[OcrWord],
    blank_fields: &mut Vec<FillableField>,
) {
    if words.len() < 2 {
        return;
    }
    let mut order: Vec<usize> = (0..words.len()).collect();
    order.sort_by(|&a, &b| words[a].rect.center().y.total_cmp(&words[b].rect.center().y));
    let mut start = 0;
    while start < order.len() {
        let base_y = words[order[start]].rect.center().y;
        let mut end = start + 1;
        while end < order.len() && (words[order[end]].rect.center().y - base_y).abs() <= 5.5 {
            end += 1;
        }
        order[start..end].sort_by(|&a, &b| words[a].rect.x.total_cmp(&words[b].rect.x));
        start = end;
    }

    for pair in order.windows(2) {
        let left = &words[pair[0]];
        let right = &words[pair[1]];
        if (left.rect.center().y - right.rect.center().y).abs() > 6.0 {
            continue;
        }
        let open_paren = left.text.ends_with('(') && right.text.starts_with(')');
        let open_bracket = left.text.ends_with('[') && right.text.starts_with(']');
        if !(open_paren || open_bracket) {
            continue;
        }
        let gap = right.rect.x - left.rect.right();
        if open_bracket && left.text.trim() == "[" && right.text.trim() == "]" && (0.0..=18.0).contains(&gap) {
            // Compact empty `[  ]` text checkbox
            let box_rect = left.rect.union(&right.rect);
            let side = box_rect.w.max(box_rect.h).clamp(10.0, 20.0);
            blank_fields.push(FillableField::new(
                page_index,
                Rect::new(box_rect.x, box_rect.y, side, side),
                FieldType::Checkbox,
                FieldSource::DetectedDigital,
            ));
        } else if (24.0..=240.0).contains(&gap) {
            let h = left.rect.h.max(right.rect.h).clamp(14.0, 22.0);
            let y = left.rect.bottom().max(right.rect.bottom()) - h + 2.0;
            blank_fields.push(FillableField::new(
                page_index,
                Rect::new(left.rect.right() + 2.0, y.max(0.0), (gap - 4.0).max(16.0), h),
                FieldType::SingleLineText,
                FieldSource::DetectedDigital,
            ));
        }
    }
}

/// Extracts underlines, checkboxes, multi-line boxes, shaded form boxes, drawing/math boxes,
/// and every individual cell of tables from vector paths AND decomposed H/V segments
/// (both stroked paths and filled thin rules, including inside Form XObjects).
fn extract_digital_path_fields(
    page_index: usize,
    page_w: f32,
    page_h: f32,
    dig: &DigitalPageObjects,
) -> Vec<FieldCandidate> {
    let mut box_fields: Vec<FieldCandidate> = Vec::new();
    let mut checkbox_fields: Vec<FieldCandidate> = Vec::new();
    let mut h_lines: Vec<Rect> = Vec::new();
    let mut v_lines: Vec<Rect> = Vec::new();

    // 1. Collect decomposed H/V segments from all stroked paths & filled thin rules
    for seg in &dig.segments {
        let x0 = seg.x1.min(seg.x2);
        let x1 = seg.x1.max(seg.x2);
        let y0 = seg.y1.min(seg.y2);
        let y1 = seg.y1.max(seg.y2);
        let dx = x1 - x0;
        let dy = y1 - y0;
        if dx >= 8.0 && dy <= 3.0 {
            h_lines.push(Rect::new(x0, (y0 + y1) * 0.5, dx, 1.0));
        } else if dy >= 8.0 && dx <= 3.0 {
            v_lines.push(Rect::new((x0 + x1) * 0.5, y0, 1.0, dy));
        }
    }

    // 2. Inspect path bounding boxes for standalone checkboxes, stroked boxes, shaded boxes, and fallback lines
    for path in &dig.paths {
        let r = path.rect;
        // Ignore full-page background/border paths
        if r.w > page_w * 0.94 && r.h > page_h * 0.94 {
            continue;
        }
        if r.w >= 32.0 && r.h <= 4.5 {
            if dig.segments.is_empty() {
                h_lines.push(r);
            }
        } else if r.h >= 24.0 && r.w <= 4.5 {
            if dig.segments.is_empty() {
                v_lines.push(r);
            }
        } else if r.w >= 7.0
            && r.w <= 24.0
            && r.h >= 7.0
            && r.h <= 24.0
            && path.has_stroke
            && !path.has_fill
            && (4..=6).contains(&path.segment_count)
        {
            let ratio = r.w / r.h;
            if (0.75..=1.35).contains(&ratio) {
                checkbox_fields.push(FieldCandidate {
                    field: FillableField::new(
                        page_index,
                        r,
                        FieldType::Checkbox,
                        FieldSource::DetectedDigital,
                    ),
                    origin: CandidateOrigin::PathBox,
                    table_row: None,
                });
            }
        } else if r.w >= 40.0
            && r.h >= 20.0
            && path.has_stroke
            && !path.has_fill
            && (4..=6).contains(&path.segment_count)
        {
            let ftype = if r.h >= 90.0 && r.w >= 120.0 {
                FieldType::DrawingMathBox
            } else if r.h >= 34.0 {
                FieldType::MultiLineText
            } else {
                FieldType::TableCell
            };
            box_fields.push(FieldCandidate {
                field: FillableField::new(page_index, r, ftype, FieldSource::DetectedDigital),
                origin: CandidateOrigin::PathBox,
                table_row: None,
            });
        } else if path.is_light_fill
            && !path.has_stroke
            && (4..=6).contains(&path.segment_count)
            && r.w >= 42.0
            && r.w <= page_w * 0.88
            && r.h >= 14.0
            && r.h <= 160.0
        {
            // Light-gray/tinted borderless form box (common in Word/Canva/web-exported PDFs)
            let ftype = if r.h >= 90.0 && r.w >= 120.0 {
                FieldType::DrawingMathBox
            } else if r.h >= 34.0 {
                FieldType::MultiLineText
            } else {
                FieldType::SingleLineText
            };
            box_fields.push(FieldCandidate {
                field: FillableField::new(page_index, r, ftype, FieldSource::DetectedDigital),
                origin: CandidateOrigin::ShadedBox,
                table_row: None,
            });
        }
    }

    // Merge colinear touching/overlapping H and V line segments
    let h_merged = merge_horizontal_lines(&h_lines);
    let v_merged = merge_vertical_lines(&v_lines);

    // 3. Detect EVERY individual table cell (and small 4-line checkboxes!) from intersecting H & V grid lines
    let grid_cands = detect_table_cells_from_lines(
        page_index,
        &h_merged,
        &v_merged,
        FieldSource::DetectedDigital,
    );

    let mut out = Vec::new();
    out.extend(checkbox_fields);
    out.extend(grid_cands.iter().cloned());

    // Keep standalone boxes ONLY if they are not already subdivided into grid cells
    for bf in box_fields {
        let cells_inside = grid_cands
            .iter()
            .filter(|tc| tc.field.rect.containment_in(&bf.field.rect) >= 0.70)
            .count();
        let dup_single = grid_cands.iter().any(|tc| {
            tc.field.rect.containment_in(&bf.field.rect) >= 0.85
                && bf.field.rect.containment_in(&tc.field.rect) >= 0.85
        });
        if cells_inside == 0 && !dup_single {
            out.push(bf);
        }
    }

    // 4. Standalone horizontal underlines (not part of any box or table grid) -> SingleLineText
    for hl in &h_merged {
        if hl.w < 30.0 {
            continue;
        }
        let part_of_grid = v_merged.iter().any(|vl| {
            vl.x >= hl.x - 5.0
                && vl.x <= hl.right() + 5.0
                && hl.y >= vl.y - 5.0
                && hl.y <= vl.bottom() + 5.0
        });
        if part_of_grid {
            continue;
        }
        let field_h = 18.0_f32;
        let rect = Rect::new(hl.x, (hl.y - field_h + 2.0).max(0.0), hl.w, field_h);
        out.push(FieldCandidate {
            field: FillableField::new(
                page_index,
                rect,
                FieldType::SingleLineText,
                FieldSource::DetectedDigital,
            ),
            origin: CandidateOrigin::PathLine,
            table_row: None,
        });
    }

    out
}

fn merge_horizontal_lines(lines: &[Rect]) -> Vec<Rect> {
    let mut sorted: Vec<Rect> = lines.to_vec();
    sorted.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut start = 0;
    while start < sorted.len() {
        let base_y = sorted[start].y;
        let mut end = start + 1;
        while end < sorted.len() && (sorted[end].y - base_y).abs() <= 2.5 {
            end += 1;
        }
        sorted[start..end].sort_by(|a, b| a.x.total_cmp(&b.x));
        start = end;
    }
    let mut out: Vec<Rect> = Vec::new();
    for l in sorted {
        if let Some(last) = out.last_mut() {
            if (l.y - last.y).abs() <= 2.5 && l.x <= last.right() + 4.5 {
                let x0 = last.x.min(l.x);
                let x1 = last.right().max(l.right());
                last.x = x0;
                last.w = x1 - x0;
                last.y = (last.y + l.y) * 0.5;
                continue;
            }
        }
        out.push(l);
    }
    out
}

fn merge_vertical_lines(lines: &[Rect]) -> Vec<Rect> {
    let mut sorted: Vec<Rect> = lines.to_vec();
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut start = 0;
    while start < sorted.len() {
        let base_x = sorted[start].x;
        let mut end = start + 1;
        while end < sorted.len() && (sorted[end].x - base_x).abs() <= 2.5 {
            end += 1;
        }
        sorted[start..end].sort_by(|a, b| a.y.total_cmp(&b.y));
        start = end;
    }
    let mut out: Vec<Rect> = Vec::new();
    for l in sorted {
        if let Some(last) = out.last_mut() {
            if (l.x - last.x).abs() <= 2.5 && l.y <= last.bottom() + 4.5 {
                let y0 = last.y.min(l.y);
                let y1 = last.bottom().max(l.bottom());
                last.y = y0;
                last.h = y1 - y0;
                last.x = (last.x + l.x) * 0.5;
                continue;
            }
        }
        out.push(l);
    }
    out
}

fn detect_table_cells_from_lines(
    page_index: usize,
    h_lines: &[Rect],
    v_lines: &[Rect],
    source: FieldSource,
) -> Vec<FieldCandidate> {
    if h_lines.len() < 2 || v_lines.len() < 2 {
        return Vec::new();
    }

    let mut ys: Vec<f32> = h_lines.iter().map(|l| l.y).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let ys = cluster_coords(&ys, 4.0);

    let mut xs: Vec<f32> = v_lines.iter().map(|l| l.x).collect();
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let xs = cluster_coords(&xs, 4.0);

    if ys.len() < 2 || xs.len() < 2 {
        return Vec::new();
    }

    let has_h = |y: f32, x0: f32, x1: f32| {
        h_lines
            .iter()
            .any(|h| (h.y - y).abs() <= 5.0 && h.x <= x0 + 6.0 && h.right() >= x1 - 6.0)
    };
    let has_v = |x: f32, y0: f32, y1: f32| {
        v_lines
            .iter()
            .any(|v| (v.x - x).abs() <= 5.0 && v.y <= y0 + 6.0 && v.bottom() >= y1 - 6.0)
    };

    let mut cells: Vec<FieldCandidate> = Vec::new();
    for i in 0..ys.len() - 1 {
        let y0 = ys[i];
        for j in (i + 1)..ys.len() {
            let y1 = ys[j];
            let band_h = y1 - y0;
            if band_h < 7.0 {
                continue;
            }
            let active_xs: Vec<f32> = xs
                .iter()
                .copied()
                .filter(|&x| has_v(x, y0, y1))
                .collect();
            if active_xs.len() < 2 {
                continue;
            }
            for cx in active_xs.windows(2) {
                let x0 = cx[0];
                let x1 = cx[1];
                let cell_w = x1 - x0;
                if cell_w < 7.0 {
                    continue;
                }
                if !has_h(y0, x0, x1) || !has_h(y1, x0, x1) {
                    continue;
                }
                let has_inner_h = ((i + 1)..j).any(|k| has_h(ys[k], x0, x1));
                if has_inner_h {
                    continue;
                }

                // Small closed square (7..=24pt) with 2 vertical edges -> Checkbox
                if active_xs.len() == 2 && cell_w <= 24.0 && band_h <= 24.0 {
                    let ratio = cell_w / band_h;
                    if (0.75..=1.35).contains(&ratio) {
                        cells.push(FieldCandidate {
                            field: FillableField::new(
                                page_index,
                                Rect::new(x0, y0, cell_w, band_h),
                                FieldType::Checkbox,
                                source,
                            ),
                            origin: if source == FieldSource::DetectedOcr {
                                CandidateOrigin::CvBox
                            } else {
                                CandidateOrigin::PathBox
                            },
                            table_row: None,
                        });
                    }
                    continue;
                }

                // Allow 10..=24pt cells inside multi-column grids temporarily so 5mm Karopapier
                // (14pt x 14pt) can be recognized and collapsed into a single DrawingMathBox.
                let is_multi_col = active_xs.len() >= 3;
                if is_multi_col {
                    if cell_w < 10.0 || band_h < 10.0 {
                        continue;
                    }
                } else if cell_w < 18.0 || band_h < 12.0 {
                    continue;
                }

                let rect = Rect::new(x0 + 1.0, y0 + 1.0, cell_w - 2.0, band_h - 2.0);
                let ftype = if is_multi_col {
                    FieldType::TableCell
                } else if rect.h >= 110.0 && rect.w >= 140.0 {
                    FieldType::DrawingMathBox
                } else if rect.h >= 48.0 && rect.w >= 200.0 {
                    FieldType::MultiLineText
                } else {
                    FieldType::TableCell
                };
                cells.push(FieldCandidate {
                    field: FillableField::new(page_index, rect, ftype, source),
                    origin: if is_multi_col {
                        CandidateOrigin::TableGrid
                    } else if source == FieldSource::DetectedOcr {
                        CandidateOrigin::CvBox
                    } else {
                        CandidateOrigin::PathBox
                    },
                    table_row: if is_multi_col { Some((0, i)) } else { None },
                });
            }
        }
    }

    // Assign connected table group IDs for multi-column table cells and collapse Karopapier
    // (squared graph-paper answer grids with dozens of tiny uniform cells) into one DrawingMathBox!
    assign_table_groups(&mut cells);
    collapse_karopapier_grids(page_index, source, &mut cells);
    // Drop any leftover non-Karopapier micro-cells that are too small to type into
    cells.retain(|c| {
        if c.origin == CandidateOrigin::TableGrid {
            c.field.rect.w >= 20.0 && c.field.rect.h >= 13.5
        } else {
            true
        }
    });
    cells
}

/// Collapses dense squared graph-paper / Karopapier writing grids (e.g., >= 20 tiny uniform cells
/// with median width <= 38pt and median height <= 24pt, common in Swiss/German math & physics
/// handouts) into a single `DrawingMathBox` instead of hundreds of unusable micro-cells.
fn collapse_karopapier_grids(
    page_index: usize,
    source: FieldSource,
    cells: &mut Vec<FieldCandidate>,
) {
    let max_gid = cells
        .iter()
        .filter_map(|c| c.table_row.map(|(g, _)| g))
        .max()
        .unwrap_or(0);
    if max_gid == 0 {
        return;
    }

    let mut collapse_gids: Vec<(usize, Rect)> = Vec::new();
    for gid in 1..=max_gid {
        let mut ws: Vec<f32> = Vec::new();
        let mut hs: Vec<f32> = Vec::new();
        let mut bbox: Option<Rect> = None;
        for c in cells.iter() {
            if let Some((g, _)) = c.table_row {
                if g == gid {
                    ws.push(c.field.rect.w);
                    hs.push(c.field.rect.h);
                    bbox = Some(match bbox {
                        Some(b) => b.union(&c.field.rect),
                        None => c.field.rect,
                    });
                }
            }
        }
        if ws.len() >= 16 {
            ws.sort_by(|a, b| a.total_cmp(b));
            hs.sort_by(|a, b| a.total_cmp(b));
            let med_w = ws[ws.len() / 2];
            let med_h = hs[hs.len() / 2];
            // Collapse either classic uniform Karopapier (<= 38x24pt) OR scanned/broken Karopapier
            // where vertical lines drop out leaving many ultra-short <= 15pt rows!
            let is_karopapier = (med_w <= 38.0 && med_h <= 24.0)
                || (ws.len() >= 20 && med_h <= 15.0 && med_w <= 110.0);
            if is_karopapier {
                if let Some(b) = bbox {
                    collapse_gids.push((gid, b));
                }
            }
        }
    }

    if collapse_gids.is_empty() {
        return;
    }

    cells.retain(|c| {
        !c.table_row
            .is_some_and(|(g, _)| collapse_gids.iter().any(|(cg, _)| *cg == g))
    });
    for (_, bbox) in collapse_gids {
        cells.push(FieldCandidate {
            field: FillableField::new(page_index, bbox, FieldType::DrawingMathBox, source),
            origin: if source == FieldSource::DetectedOcr {
                CandidateOrigin::CvBox
            } else {
                CandidateOrigin::PathBox
            },
            table_row: None,
        });
    }
}

fn assign_table_groups(cells: &mut [FieldCandidate]) {
    let table_indices: Vec<usize> = cells
        .iter()
        .enumerate()
        .filter(|(_, c)| c.origin == CandidateOrigin::TableGrid)
        .map(|(i, _)| i)
        .collect();
    if table_indices.is_empty() {
        return;
    }

    // Group table cells whose rects touch/share edges within 6pt (connected components)
    let mut group_id = vec![0usize; table_indices.len()];
    let mut next_gid = 1usize;
    for start in 0..table_indices.len() {
        if group_id[start] != 0 {
            continue;
        }
        let gid = next_gid;
        next_gid += 1;
        let mut stack = vec![start];
        group_id[start] = gid;
        while let Some(u) = stack.pop() {
            let ru = cells[table_indices[u]].field.rect;
            let expanded = Rect::from_ltrb(ru.x - 6.0, ru.y - 6.0, ru.right() + 6.0, ru.bottom() + 6.0);
            for v in 0..table_indices.len() {
                if group_id[v] == 0 && expanded.intersects(&cells[table_indices[v]].field.rect) {
                    group_id[v] = gid;
                    stack.push(v);
                }
            }
        }
    }

    // Normalize per-group row index (0 = top row of that table)
    for gid in 1..next_gid {
        let mut row_ys: Vec<f32> = table_indices
            .iter()
            .enumerate()
            .filter(|(k, _)| group_id[*k] == gid)
            .map(|(_, &idx)| cells[idx].field.rect.y)
            .collect();
        row_ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let row_ys = cluster_coords(&row_ys, 5.0);
        for (k, &idx) in table_indices.iter().enumerate() {
            if group_id[k] == gid {
                let y = cells[idx].field.rect.y;
                let r_idx = row_ys
                    .iter()
                    .enumerate()
                    .min_by(|a, b| {
                        (a.1 - y)
                            .abs()
                            .partial_cmp(&(b.1 - y).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map_or(0, |(ri, _)| ri);
                cells[idx].table_row = Some((gid, r_idx));
            }
        }
    }
}

fn cluster_coords(sorted: &[f32], tol: f32) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::new();
    for &v in sorted {
        if let Some(last) = out.last_mut() {
            if (v - *last).abs() <= tol {
                *last = (*last + v) * 0.5;
                continue;
            }
        }
        out.push(v);
    }
    out
}

fn run_leptonica_tesseract(
    page_index: usize,
    img: &RenderedImage,
    lang: &str,
    tessdata_dir: Option<&str>,
    run_tesseract: bool,
) -> (Vec<OcrWord>, Vec<FieldCandidate>) {
    let c_lang = CString::new(lang).unwrap_or_else(|_| CString::new("eng").unwrap());
    let c_dir = tessdata_dir.and_then(|s| CString::new(s).ok());
    let mut raw = CovOcrScanOutput {
        h_lines: std::ptr::null_mut(),
        h_line_count: 0,
        v_lines: std::ptr::null_mut(),
        v_line_count: 0,
        dotted_lines: std::ptr::null_mut(),
        dotted_line_count: 0,
        small_boxes: std::ptr::null_mut(),
        small_box_count: 0,
        words: std::ptr::null_mut(),
        word_count: 0,
    };

    let ok = unsafe {
        cov_ocr_scan_rgba(
            img.rgba.as_ptr(),
            img.width as c_int,
            img.height as c_int,
            img.dpi,
            c_lang.as_ptr(),
            c_dir.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            if run_tesseract { 1 } else { 0 },
            &mut raw,
        )
    };
    if ok == 0 {
        return (Vec::new(), Vec::new());
    }

    let px_to_pt = 72.0 / img.dpi.max(36.0);
    let to_rect = |b: &CovCvBox| {
        Rect::new(
            b.x as f32 * px_to_pt,
            b.y as f32 * px_to_pt,
            b.w as f32 * px_to_pt,
            b.h as f32 * px_to_pt,
        )
    };

    let mut words = Vec::new();
    let mut fields: Vec<FieldCandidate> = Vec::new();

    unsafe {
        let mut h_raw = Vec::new();
        if !raw.h_lines.is_null() && raw.h_line_count > 0 {
            for b in std::slice::from_raw_parts(raw.h_lines, raw.h_line_count as usize) {
                let r = to_rect(b);
                if r.w >= 26.0 && r.h <= 6.5 {
                    h_raw.push(Rect::new(r.x, r.y + r.h * 0.5, r.w, 1.0));
                }
            }
        }
        let mut v_raw = Vec::new();
        if !raw.v_lines.is_null() && raw.v_line_count > 0 {
            for b in std::slice::from_raw_parts(raw.v_lines, raw.v_line_count as usize) {
                let r = to_rect(b);
                if r.h >= 20.0 && r.w <= 6.5 {
                    v_raw.push(Rect::new(r.x + r.w * 0.5, r.y, 1.0, r.h));
                }
            }
        }

        // Merge colinear CV line fragments so slightly broken scanned tables connect cleanly!
        let h_lines = merge_horizontal_lines(&h_raw);
        let v_lines = merge_vertical_lines(&v_raw);

        let table_cells =
            detect_table_cells_from_lines(page_index, &h_lines, &v_lines, FieldSource::DetectedOcr);
        let has_table = !table_cells.is_empty();
        fields.extend(table_cells);

        for hl in &h_lines {
            if hl.w < 30.0 {
                continue;
            }
            if has_table
                && v_lines.iter().any(|vl| {
                    vl.x >= hl.x - 5.0
                        && vl.x <= hl.right() + 5.0
                        && hl.y >= vl.y - 5.0
                        && hl.y <= vl.bottom() + 5.0
                })
            {
                continue;
            }
            let h = 18.0_f32;
            fields.push(FieldCandidate {
                field: FillableField::new(
                    page_index,
                    Rect::new(hl.x, (hl.y - h + 2.0).max(0.0), hl.w, h),
                    FieldType::SingleLineText,
                    FieldSource::DetectedOcr,
                ),
                origin: CandidateOrigin::CvLine,
                table_row: None,
            });
        }

        if !raw.dotted_lines.is_null() && raw.dotted_line_count > 0 {
            for b in std::slice::from_raw_parts(raw.dotted_lines, raw.dotted_line_count as usize) {
                let r = to_rect(b);
                if r.w >= 30.0 {
                    let h = 18.0_f32;
                    fields.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            Rect::new(r.x, (r.y - h + 2.0).max(0.0), r.w, h),
                            FieldType::SingleLineText,
                            FieldSource::DetectedOcr,
                        ),
                        origin: CandidateOrigin::CvLine,
                        table_row: None,
                    });
                }
            }
        }

        if !raw.small_boxes.is_null() && raw.small_box_count > 0 {
            for b in std::slice::from_raw_parts(raw.small_boxes, raw.small_box_count as usize) {
                let r = to_rect(b);
                if r.w >= 9.5 && r.w <= 24.0 && r.h >= 9.5 && r.h <= 24.0 {
                    fields.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            r,
                            FieldType::Checkbox,
                            FieldSource::DetectedOcr,
                        ),
                        origin: CandidateOrigin::CvBox,
                        table_row: None,
                    });
                }
            }
        }

        if !raw.words.is_null() && raw.word_count > 0 {
            for w in std::slice::from_raw_parts(raw.words, raw.word_count as usize) {
                if w.text.is_null() {
                    continue;
                }
                let text = CStr::from_ptr(w.text).to_string_lossy().into_owned();
                let rect = Rect::new(
                    w.x as f32 * px_to_pt,
                    w.y as f32 * px_to_pt,
                    w.w as f32 * px_to_pt,
                    w.h as f32 * px_to_pt,
                );
                if is_blank_run(&text) && rect.w >= 26.0 {
                    let h = (rect.h * 1.4).clamp(14.0, 22.0);
                    fields.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            Rect::new(rect.x, (rect.bottom() - h + 2.0).max(0.0), rect.w, h),
                            FieldType::SingleLineText,
                            FieldSource::DetectedOcr,
                        ),
                        origin: CandidateOrigin::TextBlankRun,
                        table_row: None,
                    });
                } else {
                    words.push(OcrWord {
                        text,
                        rect,
                        confidence: w.confidence,
                        font_size: Some((rect.h * 0.9).clamp(7.0, 28.0)),
                        font_name: None,
                    });
                }
            }
        }

        cov_ocr_free_output(&mut raw);
    }

    (words, fields)
}

/// Extracts deduplicated embedded images/figures from PDFium image objects and attaches nearby
/// figure captions (e.g., `"Abb. 1:"`, `"Figure 2:"`, or adjacent descriptive lines).
fn extract_detected_images(
    page_index: usize,
    page_w: f32,
    page_h: f32,
    dig: &DigitalPageObjects,
    words: &[OcrWord],
) -> Vec<DetectedImage> {
    if dig.images.is_empty() {
        return Vec::new();
    }
    let page_area = (page_w * page_h).max(1.0);

    // Filter out tiny decorative icons (< 28pt) and deduplicate heavily overlapping image masks/tiles
    let mut raw: Vec<(Rect, u32, u32)> = Vec::new();
    for img in &dig.images {
        let clamped = Rect::from_ltrb(
            img.rect.x.clamp(0.0, page_w),
            img.rect.y.clamp(0.0, page_h),
            img.rect.right().clamp(0.0, page_w),
            img.rect.bottom().clamp(0.0, page_h),
        );
        if clamped.w < 28.0 || clamped.h < 28.0 {
            continue;
        }
        // Merge near-duplicate overlays (e.g., soft-mask + RGB image at identical rect)
        if let Some(existing) = raw.iter_mut().find(|(r, _, _)| {
            r.containment_in(&clamped) > 0.80 && clamped.containment_in(r) > 0.80
        }) {
            existing.0 = existing.0.union(&clamped);
            existing.1 = existing.1.max(img.pixel_width);
            existing.2 = existing.2.max(img.pixel_height);
            continue;
        }
        raw.push((clamped, img.pixel_width, img.pixel_height));
    }

    // Sort in strictly transitive reading order (top-to-bottom, left-to-right)
    raw.sort_by(|a, b| {
        let ra = (a.0.y / 16.0).round() as i32;
        let rb = (b.0.y / 16.0).round() as i32;
        ra.cmp(&rb)
            .then_with(|| a.0.x.total_cmp(&b.0.x))
            .then_with(|| a.0.y.total_cmp(&b.0.y))
    });

    // Build coarse text lines for caption attachment
    let mut sorted_words: Vec<&OcrWord> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    sort_words_reading_order(&mut sorted_words, 6.0);
    let mut text_lines: Vec<(Rect, String)> = Vec::new();
    for w in sorted_words {
        if let Some(last) = text_lines.last_mut() {
            if (w.rect.center().y - last.0.center().y).abs() <= 7.0
                && w.rect.x - last.0.right() < 26.0
            {
                last.1.push(' ');
                last.1.push_str(&w.text);
                last.0 = last.0.union(&w.rect);
                continue;
            }
        }
        text_lines.push((w.rect, w.text.clone()));
    }

    raw.into_iter()
        .enumerate()
        .map(|(idx, (rect, pw, ph))| {
            let is_full_page_scan = (rect.w * rect.h) >= page_area * 0.70;
            let caption = if is_full_page_scan {
                None
            } else {
                // Prefer caption directly below image (within 36pt), else directly above (within 28pt)
                let below = text_lines
                    .iter()
                    .filter(|(lr, _)| {
                        lr.y >= rect.bottom() - 4.0
                            && lr.y <= rect.bottom() + 36.0
                            && lr.right() >= rect.x - 16.0
                            && lr.x <= rect.right() + 16.0
                    })
                    .min_by(|a, b| {
                        let a_cap = is_caption_like(&a.1);
                        let b_cap = is_caption_like(&b.1);
                        b_cap.cmp(&a_cap).then_with(|| {
                            (a.0.y - rect.bottom())
                                .partial_cmp(&(b.0.y - rect.bottom()))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                    });
                let picked = below.or_else(|| {
                    text_lines
                        .iter()
                        .filter(|(lr, _)| {
                            lr.bottom() <= rect.y + 4.0
                                && rect.y - lr.bottom() <= 28.0
                                && lr.right() >= rect.x - 16.0
                                && lr.x <= rect.right() + 16.0
                        })
                        .min_by(|a, b| {
                            (rect.y - a.0.bottom())
                                .partial_cmp(&(rect.y - b.0.bottom()))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
                picked.map(|(_, txt)| txt.chars().take(160).collect())
            };
            DetectedImage {
                id: format!("p{}_img{}", page_index + 1, idx + 1),
                page_index,
                rect,
                pixel_width: pw,
                pixel_height: ph,
                caption,
                is_full_page_scan,
            }
        })
        .collect()
}

fn is_caption_like(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    low.starts_with("fig")
        || low.starts_with("abb")
        || low.starts_with("bild")
        || low.starts_with("grafik")
        || low.starts_with("karte")
        || low.starts_with("diagram")
        || low.starts_with("chart")
        || low.starts_with("quelle")
        || low.starts_with("source")
}

/// Word-aware precision filter and geometry refiner:
/// - Rejects underlined headings, hyperlinks, title/header/footer rules, and math fraction bars
/// - Rejects table header rows and pre-filled data cells; trims cells with short corner labels
/// - Rejects text-filled callout/instruction boxes; trims tall boxes with 1-line top prompts
/// - Rejects false-positive fields that fall inside embedded non-scan figures/diagrams
fn filter_and_refine_candidates(
    candidates: Vec<FieldCandidate>,
    words: &[OcrWord],
    detected_images: &[DetectedImage],
    page_w: f32,
    page_h: f32,
) -> Vec<FieldCandidate> {
    let figures: Vec<&DetectedImage> = detected_images
        .iter()
        .filter(|img| !img.is_full_page_scan)
        .collect();

    if words.is_empty() && figures.is_empty() {
        return candidates;
    }

    // Pre-sort word indices by Y for fast vertical window queries
    let mut y_words: Vec<&OcrWord> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    y_words.sort_by(|a, b| {
        a.rect
            .y
            .partial_cmp(&b.rect.y)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Identify multi-row table header rows (row 0 of a table with >= 2 rows where >= 60% of row 0 cells contain text)
    let mut header_groups: Vec<usize> = Vec::new();
    {
        let max_gid = candidates
            .iter()
            .filter_map(|c| c.table_row.map(|(g, _)| g))
            .max()
            .unwrap_or(0);
        for gid in 1..=max_gid {
            let mut max_row = 0usize;
            let mut row0_total = 0usize;
            let mut row0_with_text = 0usize;
            for c in &candidates {
                if let Some((g, r)) = c.table_row {
                    if g == gid {
                        max_row = max_row.max(r);
                        if r == 0 {
                            row0_total += 1;
                            if !words_in_rect(&y_words, c.field.rect, 1.5).is_empty() {
                                row0_with_text += 1;
                            }
                        }
                    }
                }
            }
            if max_row >= 1 && row0_total >= 2 && row0_with_text * 10 >= row0_total * 6 {
                header_groups.push(gid);
            }
        }
    }

    let mut out = Vec::with_capacity(candidates.len());
    for mut cand in candidates {
        // Always trust explicit AcroForm widgets
        if cand.origin == CandidateOrigin::AcroForm {
            out.push(cand);
            continue;
        }

        // Reject Table-of-Contents dot leaders (`Einleitung ........... 3`) where a blank run
        // sits directly before a standalone right-aligned page number!
        if cand.origin == CandidateOrigin::TextBlankRun
            && cand.field.field_type == FieldType::SingleLineText
            && is_toc_dot_leader(cand.field.rect, &y_words, page_w)
        {
            continue;
        }
        if cand.origin == CandidateOrigin::TextBlankRun {
            out.push(cand);
            continue;
        }

        // Reject CV checkbox false positives that sit inside an alphanumeric OCR word (e.g. 'O'/'0')
        if cand.field.field_type == FieldType::Checkbox {
            if cand.origin == CandidateOrigin::CvBox {
                let inside_word = y_words.iter().any(|w| {
                    w.text.chars().any(|ch| ch.is_alphanumeric())
                        && cand.field.rect.containment_in(&w.rect) > 0.55
                });
                if inside_word {
                    continue;
                }
            }
            out.push(cand);
            continue;
        }

        // Reject vector/CV lines and boxes that sit inside an embedded photo/diagram/figure
        if figures
            .iter()
            .any(|img| cand.field.rect.containment_in(&img.rect) > 0.65)
        {
            continue;
        }

        // Skip detected table header row cells (their text still serves as column labels!)
        if let Some((gid, 0)) = cand.table_row {
            if header_groups.contains(&gid) {
                continue;
            }
        }

        match cand.origin {
            CandidateOrigin::PathLine | CandidateOrigin::CvLine => {
                let r = cand.field.rect;
                let line_y = r.bottom() - 2.0;

                // Reject short stray CV horizontal specks (< 58pt) unless preceded by a `Label:` on the left
                if cand.origin == CandidateOrigin::CvLine && r.w < 58.0 {
                    let has_colon_lbl = y_words.iter().any(|w| {
                        (w.rect.bottom() - line_y).abs() <= 10.0
                            && w.rect.right() <= r.x + 6.0
                            && r.x - w.rect.right() <= 45.0
                            && (w.text.ends_with(':') || w.text.ends_with('='))
                    });
                    if !has_colon_lbl {
                        continue;
                    }
                }

                // Reject full-width decorative header/footer divider rules
                let is_header_footer_band = line_y < page_h * 0.11 || line_y > page_h * 0.89;
                if is_header_footer_band && r.w > page_w * 0.78 {
                    let has_left_label = y_words.iter().any(|w| {
                        (w.rect.bottom() - line_y).abs() <= 8.0
                            && w.rect.right() <= r.x + 4.0
                            && r.x - w.rect.right() <= 80.0
                    });
                    if !has_left_label {
                        continue;
                    }
                }

                // Check words sitting directly on top of the underline
                let band = Rect::new(r.x, (line_y - 14.0).max(0.0), r.w, 15.0);
                let above = words_overlapping_band(&y_words, band);
                if !above.is_empty() {
                    let cov = horizontal_coverage(r.x, r.right(), &above);
                    if cov > 0.35 {
                        // Underlined heading, hyperlink, or rule right below a title line
                        continue;
                    }
                    // Check for math fraction bar: words closely above AND closely below a short/medium line
                    if r.w <= 180.0 {
                        let below_band = Rect::new(r.x, line_y + 1.0, r.w, 13.0);
                        let below = words_overlapping_band(&y_words, below_band);
                        if !below.is_empty() && horizontal_coverage(r.x, r.right(), &below) > 0.25 {
                            continue;
                        }
                    }
                    // If words only intrude on the left prefix of the line, trim start past them
                    let max_left_intruder = above
                        .iter()
                        .filter(|w| w.rect.right() < r.x + r.w * 0.45)
                        .map(|w| w.rect.right())
                        .fold(f32::NEG_INFINITY, f32::max);
                    if max_left_intruder.is_finite() && max_left_intruder > r.x {
                        let new_x = max_left_intruder + 3.0;
                        let new_w = r.right() - new_x;
                        if new_w < 24.0 {
                            continue;
                        }
                        cand.field.rect.x = new_x;
                        cand.field.rect.w = new_w;
                        cand.field.id = crate::model::FieldId::deterministic(
                            cand.field.page_index,
                            cand.field.rect,
                            cand.field.field_type,
                        );
                    }
                }
                out.push(cand);
            }

            CandidateOrigin::TableGrid => {
                let r = cand.field.rect;
                let inside = words_in_rect(&y_words, r, 1.5);
                if inside.is_empty() {
                    out.push(cand);
                    continue;
                }
                let cov = horizontal_coverage(r.x, r.right(), &inside);
                let text_right = inside
                    .iter()
                    .map(|w| w.rect.right())
                    .fold(r.x, f32::max);
                let text_bottom = inside
                    .iter()
                    .map(|w| w.rect.bottom())
                    .fold(r.y, f32::max);
                let char_len: usize = inside.iter().map(|w| w.text.chars().count()).sum();
                let right_blank = r.right() - text_right;
                let bottom_blank = r.bottom() - text_bottom;

                // Only keep a table cell that already contains text if it's clearly a form-cell
                // prompt (e.g. ends with `:` like `Name:     `, or is a tall box with a small
                // top-left corner caption and generous blank area below). Otherwise it is a
                // pre-filled row-label or data cell (e.g. `Row 1`, `Trial A`, `12.5`) -> reject!
                let joined_text: String = inside
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let trimmed_text = joined_text.trim();
                let is_prompt_prefix = trimmed_text.ends_with(':') || trimmed_text.ends_with('=');

                if is_prompt_prefix && cov < 0.55 && char_len <= 24 && right_blank >= 30.0 {
                    let new_x = text_right + 4.0;
                    cand.field.rect.x = new_x;
                    cand.field.rect.w = (r.right() - new_x).max(20.0);
                    cand.field.id = crate::model::FieldId::deterministic(
                        cand.field.page_index,
                        cand.field.rect,
                        cand.field.field_type,
                    );
                    out.push(cand);
                } else if r.h >= 36.0
                    && (text_bottom - r.y) <= r.h * 0.40
                    && bottom_blank >= 20.0
                    && (is_prompt_prefix || char_len <= 18)
                {
                    // Tall form-grid cell with tiny top-left caption + clear writable area below
                    let new_y = text_bottom + 3.0;
                    cand.field.rect.y = new_y;
                    cand.field.rect.h = (r.bottom() - new_y).max(14.0);
                    cand.field.id = crate::model::FieldId::deterministic(
                        cand.field.page_index,
                        cand.field.rect,
                        cand.field.field_type,
                    );
                    out.push(cand);
                }
                // Otherwise: pre-filled data cell or row-label cell -> reject!
            }

            CandidateOrigin::PathBox | CandidateOrigin::CvBox | CandidateOrigin::ShadedBox => {
                let r = cand.field.rect;
                let inside = words_in_rect(&y_words, r, 2.0);
                if inside.is_empty() {
                    out.push(cand);
                    continue;
                }

                // Shaded borderless boxes containing significant printed text are banners/headers/callouts
                if cand.origin == CandidateOrigin::ShadedBox {
                    let cov = horizontal_coverage(r.x, r.right(), &inside);
                    if cov > 0.22 || inside.len() >= 2 {
                        continue;
                    }
                }

                // Count distinct text rows inside the box
                let mut row_ys: Vec<f32> = inside.iter().map(|w| w.rect.center().y).collect();
                row_ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let rows = cluster_coords(&row_ys, 7.0);
                let text_bottom = inside
                    .iter()
                    .map(|w| w.rect.bottom())
                    .fold(r.y, f32::max);
                let text_right = inside
                    .iter()
                    .map(|w| w.rect.right())
                    .fold(r.x, f32::max);
                let cov = horizontal_coverage(r.x, r.right(), &inside);

                // Box filled with a paragraph / multi-line instructions -> reject callout box!
                if rows.len() >= 2 && (text_bottom - r.y) > r.h * 0.35 {
                    continue;
                }
                if rows.len() >= 3 {
                    continue;
                }

                // Tall box with a 1-line prompt at the top (e.g. "Show your work:") + large blank area below
                if rows.len() == 1 && (r.bottom() - text_bottom) >= 36.0 {
                    let new_y = text_bottom + 4.0;
                    cand.field.rect.y = new_y;
                    cand.field.rect.h = (r.bottom() - new_y).max(24.0);
                    cand.field.id = crate::model::FieldId::deterministic(
                        cand.field.page_index,
                        cand.field.rect,
                        cand.field.field_type,
                    );
                    out.push(cand);
                } else if rows.len() == 1 && cov < 0.42 && (r.right() - text_right) >= 40.0 {
                    // Single-row box with left prefix label + blank right half
                    let new_x = text_right + 4.0;
                    cand.field.rect.x = new_x;
                    cand.field.rect.w = (r.right() - new_x).max(24.0);
                    cand.field.id = crate::model::FieldId::deterministic(
                        cand.field.page_index,
                        cand.field.rect,
                        cand.field.field_type,
                    );
                    out.push(cand);
                }
                // Otherwise dense printed text box -> reject!
            }

            CandidateOrigin::ColonInfer | CandidateOrigin::AcroForm | CandidateOrigin::TextBlankRun => {
                out.push(cand);
            }
        }
    }

    out
}

fn words_in_rect<'a>(y_sorted: &[&'a OcrWord], rect: Rect, inset: f32) -> Vec<&'a OcrWord> {
    let inner = Rect::from_ltrb(
        rect.x + inset,
        rect.y + inset,
        (rect.right() - inset).max(rect.x + inset),
        (rect.bottom() - inset).max(rect.y + inset),
    );
    let lo = y_sorted.partition_point(|w| w.rect.y < inner.y - 24.0);
    let mut out = Vec::new();
    for w in &y_sorted[lo..] {
        if w.rect.y > inner.bottom() {
            break;
        }
        let c = w.rect.center();
        if inner.contains_point(c) {
            out.push(*w);
        }
    }
    out
}

fn words_overlapping_band<'a>(y_sorted: &[&'a OcrWord], band: Rect) -> Vec<&'a OcrWord> {
    let lo = y_sorted.partition_point(|w| w.rect.y < band.y - 24.0);
    let mut out = Vec::new();
    for w in &y_sorted[lo..] {
        if w.rect.y > band.bottom() {
            break;
        }
        if w.rect.intersects(&band) {
            // Require meaningful vertical overlap (>= 35% of word height)
            let ov_y = w.rect.bottom().min(band.bottom()) - w.rect.y.max(band.y);
            if ov_y >= w.rect.h.min(band.h) * 0.35 {
                out.push(*w);
            }
        }
    }
    out
}

/// Computes fraction of `[x0, x1]` covered horizontally by the union of `words` intervals.
fn horizontal_coverage(x0: f32, x1: f32, words: &[&OcrWord]) -> f32 {
    let span = (x1 - x0).max(1.0);
    let mut intervals: Vec<(f32, f32)> = words
        .iter()
        .filter_map(|w| {
            let a = w.rect.x.max(x0);
            let b = w.rect.right().min(x1);
            if b > a {
                Some((a, b))
            } else {
                None
            }
        })
        .collect();
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut covered = 0.0_f32;
    let mut cur_a = intervals[0].0;
    let mut cur_b = intervals[0].1;
    for &(a, b) in &intervals[1..] {
        if a <= cur_b + 1.0 {
            cur_b = cur_b.max(b);
        } else {
            covered += cur_b - cur_a;
            cur_a = a;
            cur_b = b;
        }
    }
    covered += cur_b - cur_a;
    (covered / span).clamp(0.0, 1.0)
}

fn is_toc_dot_leader(rect: Rect, y_words: &[&OcrWord], page_w: f32) -> bool {
    let mid_y = rect.center().y;
    // Must have a heading/label on the left (not ending with `:`/`=`) AND a short standalone
    // page number directly to the right (with no `/` or unit following it).
    let right_num = y_words.iter().find(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.x >= rect.right() - 2.0
            && w.rect.x - rect.right() <= 85.0
            && is_page_number_token(&w.text)
    });
    let Some(num_word) = right_num else {
        return false;
    };
    let has_trailing_after_num = y_words.iter().any(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.x > num_word.rect.right() + 1.0
            && w.rect.x - num_word.rect.right() <= 60.0
    });
    if has_trailing_after_num {
        return false;
    }
    let _ = page_w;
    let has_left_heading = y_words.iter().any(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.right() <= rect.x + 4.0
            && rect.x - w.rect.right() <= 36.0
            && !w.text.ends_with(':')
            && !w.text.ends_with('=')
    });
    has_left_heading
}

fn is_page_number_token(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 5 {
        return false;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    t.chars()
        .all(|c| matches!(c, 'i' | 'v' | 'x' | 'I' | 'V' | 'X'))
}

fn is_common_form_label(label: &str) -> bool {
    let clean = label.trim().trim_end_matches(':').trim().to_ascii_lowercase();
    const KNOWN: &[&str] = &[
        "name",
        "full name",
        "first name",
        "last name",
        "student",
        "student name",
        "teacher",
        "instructor",
        "date",
        "class",
        "course",
        "period",
        "section",
        "group",
        "grade",
        "score",
        "points",
        "total",
        "mark",
        "id",
        "student id",
        "email",
        "e-mail",
        "phone",
        "tel",
        "address",
        "city",
        "zip",
        "signature",
        "answer",
        "result",
        "solution",
        "datum",
        "klasse",
        "vorname",
        "nachname",
        "schüler",
        "lehrer",
        "fach",
        "punkte",
        "note",
        "unterschrift",
        "antwort",
        "lösung",
        "ergebnis",
    ];
    KNOWN.iter().any(|&k| clean == k || clean.ends_with(&format!(" {k}")))
}

/// High-precision inference for borderless inline form fields following short `Label:` tokens
/// (e.g., `Name:          Date:          ` or `Score:      / 20`) when no rule or box is drawn.
fn infer_colon_label_fields(
    page_index: usize,
    words: &[OcrWord],
    existing: &[FieldCandidate],
    detected_images: &[DetectedImage],
    page_w: f32,
    _page_h: f32,
) -> Vec<FieldCandidate> {
    if words.is_empty() {
        return Vec::new();
    }

    // Group words into same-row segments split on horizontal gaps >= 20pt
    let mut sorted: Vec<&OcrWord> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    sort_words_reading_order(&mut sorted, 5.5);

    struct Seg {
        rect: Rect,
        text: String,
        word_count: usize,
        font_size: f32,
    }

    let mut segs: Vec<Seg> = Vec::new();
    for w in sorted {
        let fsz = w.font_size.unwrap_or(w.rect.h.max(9.0));
        if let Some(last) = segs.last_mut() {
            let same_row = (w.rect.center().y - last.rect.center().y).abs() <= 6.0;
            let gap = w.rect.x - last.rect.right();
            if same_row && gap >= -2.0 && gap <= fsz.max(9.0) * 1.65 {
                last.text.push(' ');
                last.text.push_str(&w.text);
                last.rect = last.rect.union(&w.rect);
                last.word_count += 1;
                continue;
            }
        }
        segs.push(Seg {
            rect: w.rect,
            text: w.text.clone(),
            word_count: 1,
            font_size: fsz,
        });
    }

    let mut inferred = Vec::new();
    for (idx, seg) in segs.iter().enumerate() {
        let trimmed = seg.text.trim();
        if !trimmed.ends_with(':') || trimmed.len() < 2 || trimmed.len() > 30 || seg.word_count > 3 {
            continue;
        }
        // Skip numbered question headings like "1. Simplify:" or "2) Explain:"
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        // Skip numbered headings like "1. Instructions:" or prose introducers like "Note:" / "Example:"
        let lower = trimmed.trim_end_matches(':').trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "note" | "notes" | "hint" | "hints" | "example" | "examples" | "directions"
                | "instructions" | "warning" | "caution" | "tip" | "summary" | "figure"
                | "table" | "part" | "section" | "chapter" | "problem" | "question" | "hinweis"
                | "beispiel" | "aufgabe" | "anleitung"
        ) {
            continue;
        }

        // Find next segment on the same horizontal row to the right
        let next_same_row = segs
            .iter()
            .enumerate()
            .filter(|(j, other)| {
                *j != idx
                    && (other.rect.center().y - seg.rect.center().y).abs() <= 7.0
                    && other.rect.x > seg.rect.right() + 2.0
            })
            .min_by(|a, b| {
                a.1.rect
                    .x
                    .partial_cmp(&b.1.rect.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(_, o)| o);

        let multi_colon_row = segs.iter().enumerate().any(|(j, other)| {
            j != idx
                && (other.rect.center().y - seg.rect.center().y).abs() <= 7.0
                && other.text.trim().ends_with(':')
                && other.word_count <= 3
        });

        let right_limit = match next_same_row {
            Some(nr) => (nr.rect.x - 8.0).min(seg.rect.right() + 240.0),
            None => (page_w - 42.0).min(seg.rect.right() + 220.0),
        };
        let avail_w = right_limit - (seg.rect.right() + 4.0);
        if avail_w < 55.0 {
            continue;
        }

        // Only infer if it's a recognized form label OR part of a multi-label row (`Name:    Date:`)
        if !is_common_form_label(trimmed) && !multi_colon_row {
            continue;
        }

        let h = (seg.font_size * 1.35).clamp(14.0, 22.0);
        let field_rect = Rect::new(
            seg.rect.right() + 4.0,
            (seg.rect.bottom() - h + 2.0).max(0.0),
            avail_w,
            h,
        );

        // Skip if an existing detected field already sits right after this label
        let already_covered = existing.iter().any(|c| {
            let cr = c.field.rect;
            cr.intersects(&field_rect)
                || ((cr.center().y - field_rect.center().y).abs() <= 14.0
                    && cr.x >= seg.rect.right() - 6.0
                    && cr.x <= field_rect.x + 28.0)
        });
        if already_covered {
            continue;
        }

        // Skip if the inferred blank region overlaps an embedded non-scan figure/photo
        if detected_images
            .iter()
            .any(|img| !img.is_full_page_scan && field_rect.containment_in(&img.rect) > 0.35)
        {
            continue;
        }

        inferred.push(FieldCandidate {
            field: FillableField::new(
                page_index,
                field_rect,
                FieldType::SingleLineText,
                FieldSource::DetectedDigital,
            ),
            origin: CandidateOrigin::ColonInfer,
            table_row: None,
        });
    }

    inferred
}

/// Prevents vertically stacked single-line answer rules from overlapping one another.
fn resolve_stacked_line_overlaps(cands: &mut [FieldCandidate]) {
    let n = cands.len();
    for i in 0..n {
        if cands[i].field.field_type != FieldType::SingleLineText {
            continue;
        }
        let mut min_top = cands[i].field.rect.y;
        let ri = cands[i].field.rect;
        for j in 0..n {
            if i == j || cands[j].field.field_type != FieldType::SingleLineText {
                continue;
            }
            let rj = cands[j].field.rect;
            // rj is directly above ri with overlapping X span
            if rj.bottom() <= ri.bottom() - 6.0
                && rj.bottom() > min_top
                && rj.x < ri.right() - 8.0
                && rj.right() > ri.x + 8.0
            {
                min_top = min_top.max(rj.bottom() + 1.0);
            }
        }
        if min_top > cands[i].field.rect.y && ri.bottom() - min_top >= 10.0 {
            cands[i].field.rect.h = ri.bottom() - min_top;
            cands[i].field.rect.y = min_top;
            cands[i].field.id = crate::model::FieldId::deterministic(
                cands[i].field.page_index,
                cands[i].field.rect,
                cands[i].field.field_type,
            );
        }
    }
}

fn candidate_priority(c: &FieldCandidate) -> u8 {
    let base = match c.origin {
        CandidateOrigin::AcroForm => 100,
        CandidateOrigin::TableGrid => 80,
        CandidateOrigin::PathBox => 75,
        CandidateOrigin::TextBlankRun => 70,
        CandidateOrigin::PathLine => 60,
        CandidateOrigin::ShadedBox => 55,
        CandidateOrigin::CvBox => 50,
        CandidateOrigin::CvLine => 45,
        CandidateOrigin::ColonInfer => 35,
    };
    let type_bonus = match c.field.field_type {
        FieldType::Checkbox => 12,
        FieldType::TableCell => 8,
        FieldType::DrawingMathBox => 6,
        FieldType::MultiLineText => 4,
        FieldType::SingleLineText => 0,
    };
    base + type_bonus
}

fn deduplicate_candidates(mut cands: Vec<FieldCandidate>) -> Vec<FillableField> {
    // Higher-priority candidates win when overlapping across types or sources
    cands.sort_by(|a, b| candidate_priority(b).cmp(&candidate_priority(a)));

    let mut out: Vec<FillableField> = Vec::with_capacity(cands.len());
    for c in cands {
        let f = c.field;
        let dup = out.iter().any(|e| {
            if e.id == f.id {
                return true;
            }
            let c_ef = e.rect.containment_in(&f.rect);
            let c_fe = f.rect.containment_in(&e.rect);
            // Same type: standard >= 65% containment deduplication
            if e.field_type == f.field_type {
                return c_ef > 0.65 || c_fe > 0.65;
            }
            // Cross-type: allow small checkboxes inside larger boxes, otherwise reject heavy overlap
            if f.field_type == FieldType::Checkbox || e.field_type == FieldType::Checkbox {
                return c_ef > 0.70 && c_fe > 0.70;
            }
            // Reject standalone underline sitting on/inside an existing box or table cell
            if f.field_type == FieldType::SingleLineText
                && matches!(
                    e.field_type,
                    FieldType::TableCell | FieldType::MultiLineText | FieldType::DrawingMathBox
                )
                && c_fe > 0.55
            {
                return true;
            }
            c_ef > 0.70 && c_fe > 0.70
        });
        if !dup {
            out.push(f);
        }
    }
    out
}

/// Groups OCR words into text lines and attaches nearest label (left for lines, right/left for
/// checkboxes, header+row for table cells, left/above for boxes) and nearest preceding prompt.
fn attach_labels_and_prompts(fields: &mut [FillableField], words: &[OcrWord]) {
    if words.is_empty() {
        return;
    }

    let mut sorted_words: Vec<&OcrWord> = words.iter().collect();
    sort_words_reading_order(&mut sorted_words, 6.0);

    struct TextLine {
        rect: Rect,
        text: String,
        font_hint: Option<FontHint>,
    }

    let mut lines: Vec<TextLine> = Vec::new();
    for w in sorted_words {
        if let Some(last) = lines.last_mut() {
            let same_row = (w.rect.center().y - last.rect.center().y).abs() <= 7.0;
            if same_row && w.rect.x - last.rect.right() < 24.0 && w.rect.x >= last.rect.x - 4.0 {
                last.text.push(' ');
                last.text.push_str(&w.text);
                last.rect = last.rect.union(&w.rect);
                continue;
            }
        }
        let hint = w.font_size.map(|sz| {
            FontHint::new(
                w.font_name
                    .as_deref()
                    .map(FontFamilyHint::from_pdf_font_name)
                    .unwrap_or(FontFamilyHint::Sans),
                sz,
                w.font_name.clone(),
            )
        });
        lines.push(TextLine {
            rect: w.rect,
            text: w.text.clone(),
            font_hint: hint,
        });
    }

    for field in fields.iter_mut() {
        let fc = field.rect.center();

        match field.field_type {
            FieldType::Checkbox => {
                // Right of checkbox on same row first; fall back to left of checkbox
                let right_lbl = lines
                    .iter()
                    .filter(|l| {
                        (l.rect.center().y - fc.y).abs() <= 12.0
                            && l.rect.x >= field.rect.right() - 2.0
                            && l.rect.x - field.rect.right() <= 110.0
                    })
                    .min_by(|a, b| {
                        (a.rect.x - field.rect.right())
                            .partial_cmp(&(b.rect.x - field.rect.right()))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                let picked = right_lbl.or_else(|| {
                    lines
                        .iter()
                        .filter(|l| {
                            (l.rect.center().y - fc.y).abs() <= 12.0
                                && l.rect.right() <= field.rect.x + 2.0
                                && field.rect.x - l.rect.right() <= 100.0
                        })
                        .min_by(|a, b| {
                            (field.rect.x - a.rect.right())
                                .partial_cmp(&(field.rect.x - b.rect.right()))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
                if let Some(l) = picked {
                    field.label = Some(l.text.clone());
                    field.font_hint = l.font_hint.clone();
                }
            }
            FieldType::TableCell => {
                let col_hdr = lines
                    .iter()
                    .filter(|l| {
                        l.rect.bottom() <= field.rect.y + 4.0
                            && l.rect.center().x >= field.rect.x - 8.0
                            && l.rect.center().x <= field.rect.right() + 8.0
                    })
                    .min_by(|a, b| {
                        (field.rect.y - a.rect.bottom())
                            .partial_cmp(&(field.rect.y - b.rect.bottom()))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                let row_lbl = lines
                    .iter()
                    .filter(|l| {
                        (l.rect.center().y - fc.y).abs() <= 14.0
                            && l.rect.right() <= field.rect.x + 4.0
                    })
                    .min_by(|a, b| {
                        (field.rect.x - a.rect.right())
                            .partial_cmp(&(field.rect.x - b.rect.right()))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                match (col_hdr, row_lbl) {
                    (Some(h), Some(r)) => {
                        field.label = Some(format!("{} / {}", h.text, r.text));
                        field.font_hint = h.font_hint.clone().or_else(|| r.font_hint.clone());
                    }
                    (Some(h), None) => {
                        field.label = Some(h.text.clone());
                        field.font_hint = h.font_hint.clone();
                    }
                    (None, Some(r)) => {
                        field.label = Some(r.text.clone());
                        field.font_hint = r.font_hint.clone();
                    }
                    (None, None) => {}
                }
            }
            _ => {
                // Left of line/box on same row; for boxes fall back to label right above top-left
                let left_lbl = lines
                    .iter()
                    .filter(|l| {
                        (l.rect.center().y - fc.y).abs() <= 14.0
                            && l.rect.right() <= field.rect.x + 6.0
                            && field.rect.x - l.rect.right() <= 160.0
                    })
                    .min_by(|a, b| {
                        (field.rect.x - a.rect.right())
                            .partial_cmp(&(field.rect.x - b.rect.right()))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                let picked = left_lbl.or_else(|| {
                    if matches!(
                        field.field_type,
                        FieldType::MultiLineText | FieldType::DrawingMathBox
                    ) {
                        lines
                            .iter()
                            .filter(|l| {
                                l.rect.bottom() <= field.rect.y + 4.0
                                    && field.rect.y - l.rect.bottom() <= 24.0
                                    && l.rect.x <= field.rect.right()
                                    && l.rect.right() >= field.rect.x - 16.0
                            })
                            .min_by(|a, b| {
                                (field.rect.y - a.rect.bottom())
                                    .partial_cmp(&(field.rect.y - b.rect.bottom()))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                    } else {
                        None
                    }
                });
                if let Some(l) = picked {
                    field.label = Some(l.text.clone());
                    field.font_hint = l.font_hint.clone();
                }
            }
        }

        // Nearest preceding prompt/question heading above the field
        let prompt = lines
            .iter()
            .filter(|l| {
                l.rect.bottom() <= field.rect.y + 4.0 && field.rect.y - l.rect.bottom() <= 140.0
            })
            .filter(|l| {
                let t = l.text.trim();
                t.ends_with(':')
                    || t.ends_with('?')
                    || t.chars().next().map_or(false, |c| c.is_ascii_digit())
                    || t.len() >= 18
            })
            .min_by(|a, b| {
                (field.rect.y - a.rect.bottom())
                    .partial_cmp(&(field.rect.y - b.rect.bottom()))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        if let Some(p) = prompt {
            if field.label.as_deref() != Some(p.text.as_str()) {
                field.prompt = Some(p.text.clone());
            }
            if field.font_hint.is_none() {
                field.font_hint = p.font_hint.clone();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum ScanEvent {
    PageScanned(PageScanResult),
    AllComplete { total_fields: usize },
}

/// Lazy background OCR/CV worker prioritizing the visible page (Spec §2 & §5).
pub struct OcrWorker {
    queue: Arc<Mutex<Vec<(usize, usize, f32, f32)>>>,
    wake_tx: mpsc::Sender<()>,
    pub rx: mpsc::Receiver<ScanEvent>,
    _handle: thread::JoinHandle<()>,
}

impl OcrWorker {
    pub fn spawn(
        pdf_engine: Arc<dyn PdfEngine>,
        backend: Arc<dyn OcrBackend>,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let queue: Arc<Mutex<Vec<(usize, usize, f32, f32)>>> = Arc::new(Mutex::new(Vec::new()));
        let queue_bg = Arc::clone(&queue);
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let (ev_tx, ev_rx) = mpsc::channel::<ScanEvent>();

        let handle = thread::Builder::new()
            .name("covalence-ocr".to_string())
            .spawn(move || {
                let mut total_fields = 0usize;
                loop {
                    let next_job = {
                        let mut q = queue_bg.lock().unwrap();
                        if q.is_empty() {
                            None
                        } else {
                            Some(q.remove(0))
                        }
                    };
                    match next_job {
                        Some((page_index, orig_page_index, w, h)) => {
                            let digital = pdf_engine.extract_digital(orig_page_index).ok();
                            let need_raster = digital.as_ref().map_or(true, |d| {
                                d.chars.len() < 8 || d.paths.is_empty() || d.has_large_image
                            });
                            let rendered = if need_raster {
                                pdf_engine.render_page(orig_page_index, 150.0).ok()
                            } else {
                                None
                            };
                            let res = backend.scan_page(
                                page_index,
                                w,
                                h,
                                digital.as_ref(),
                                rendered.as_ref(),
                            );
                            total_fields += res.fields.len();
                            let _ = ev_tx.send(ScanEvent::PageScanned(res));
                            if let Some(cb) = &on_event {
                                cb();
                            }
                            let is_now_empty = queue_bg.lock().unwrap().is_empty();
                            if is_now_empty {
                                let _ = ev_tx.send(ScanEvent::AllComplete { total_fields });
                                if let Some(cb) = &on_event {
                                    cb();
                                }
                                total_fields = 0;
                            }
                        }
                        None => {
                            if wake_rx.recv().is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .expect("failed to spawn ocr worker");

        Self {
            queue,
            wake_tx,
            rx: ev_rx,
            _handle: handle,
        }
    }

    /// Enqueues pages to scan, putting `priority_page` at the front of the queue.
    pub fn enqueue_pages(&self, jobs: Vec<(usize, usize, f32, f32)>, priority_page: usize) {
        let mut q = self.queue.lock().unwrap();
        for job in jobs {
            if !q.iter().any(|j| j.0 == job.0) {
                if job.0 == priority_page {
                    q.insert(0, job);
                } else {
                    q.push(job);
                }
            }
        }
        let _ = self.wake_tx.send(());
    }

    /// Moves `page_index` to the front of the pending scan queue if not yet scanned.
    pub fn prioritize(&self, page_index: usize) {
        let mut q = self.queue.lock().unwrap();
        if let Some(pos) = q.iter().position(|j| j.0 == page_index) {
            let job = q.remove(pos);
            q.insert(0, job);
        }
    }
}
