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

#[repr(C)]
struct CovOcrCropSession {
    _private: [u8; 0],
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
    fn cov_ocr_crop_session_new(
        lang: *const c_char,
        tessdata_dir: *const c_char,
        whitelist: *const c_char,
    ) -> *mut CovOcrCropSession;
    fn cov_ocr_crop_session_recognize_gray(
        session: *mut CovOcrCropSession,
        gray: *const u8,
        width: c_int,
        height: c_int,
        psm: c_int,
        out_confidence: *mut c_float,
    ) -> *mut c_char;
    fn cov_ocr_crop_session_destroy(session: *mut CovOcrCropSession);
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

/// Short-lived RAII crop OCR session reused across variants/PSMs within a single
/// `convert_strokes_to_field` call so Tesseract's LSTM model is loaded once and freed on Drop.
pub(crate) struct OcrCropSession {
    raw: *mut CovOcrCropSession,
}

impl OcrCropSession {
    pub(crate) fn recognize_gray(
        &mut self,
        gray: &[u8],
        width: u32,
        height: u32,
        psm: i32,
    ) -> (String, f32) {
        if self.raw.is_null()
            || width == 0
            || height == 0
            || gray.len() < (width as usize * height as usize)
        {
            return (String::new(), 0.0);
        }
        let mut conf: c_float = 0.0;
        let ptr = unsafe {
            cov_ocr_crop_session_recognize_gray(
                self.raw,
                gray.as_ptr(),
                width as c_int,
                height as c_int,
                psm as c_int,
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

impl Drop for OcrCropSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { cov_ocr_crop_session_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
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

    pub(crate) fn open_crop_session(&self, whitelist: Option<&str>) -> Option<OcrCropSession> {
        let c_lang = CString::new(self.languages.as_str())
            .unwrap_or_else(|_| CString::new("eng").unwrap());
        let c_dir = self
            .tessdata_dir
            .as_deref()
            .and_then(|d| CString::new(d).ok());
        let c_wl = whitelist.and_then(|w| CString::new(w).ok());
        let raw = unsafe {
            cov_ocr_crop_session_new(
                c_lang.as_ptr(),
                c_dir.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                c_wl.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            )
        };
        if raw.is_null() {
            None
        } else {
            Some(OcrCropSession { raw })
        }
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

        // Stage 2 & 3: Leptonica CV + Tesseract only on scanned or large-image-backed pages
        // (skip unnecessary CV on plain digital prose pages where chars.len() >= 8 && !has_large_image).
        if let Some(img) = rendered {
            let run_tess = !has_digital_text;
            let need_cv = !has_digital_text || has_large_image;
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

        // Stage 4: Extract detected embedded images/figures (with captions) & Rnote infinite-canvas regions
        let rnote_sheet_union = digital.and_then(|dig| detect_rnote_sheet_bounds(dig, page_w, page_h));
        let detected_images = digital
            .map(|dig| {
                extract_detected_images(page_index, page_w, page_h, rnote_sheet_union, dig, &words)
            })
            .unwrap_or_default();

        // Word-aware precision filtering & trimming (eliminates underlined headings,
        // fraction bars, decorative header/footer rules, table header rows, text callout boxes,
        // and false-positive lines/boxes inside embedded photos/diagrams)
        let mut filtered =
            filter_and_refine_candidates(candidates, &words, &detected_images, page_w, page_h);

        // Stage 4a: Unify Rnote infinite-canvas regions (right & bottom background grid areas outside
        // embedded sheets) into coherent single writable DrawingMathBox fields (never fragmented
        // micro-cells or empty!).
        if let Some(sheet_union) = rnote_sheet_union {
            unify_rnote_infinite_canvas(page_index, page_w, page_h, sheet_union, &mut filtered);
        }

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
    let mut words: Vec<OcrWord> = Vec::with_capacity((dig.chars.len() / 5).min(2048));
    let mut blank_fields: Vec<FillableField> = Vec::new();

    if dig.chars.is_empty() {
        return (words, blank_fields);
    }

    struct CharSpan {
        ch: char,
        rect: Rect,
    }

    let mut cur_chars: Vec<CharSpan> = Vec::with_capacity(32);
    let mut scratch = String::with_capacity(64);
    let mut cur_font_sz = 0.0_f32;
    let mut cur_font_name: &str = "";
    let mut prev_right = 0.0_f32;
    let mut prev_mid_y = 0.0_f32;

    let flush_word = |spans: &mut Vec<CharSpan>,
                      scratch: &mut String,
                      fsz: f32,
                      fname: &str,
                      words: &mut Vec<OcrWord>,
                      blank_fields: &mut Vec<FillableField>| {
        if spans.is_empty() {
            return;
        }
        scratch.clear();
        for s in spans.iter() {
            scratch.push(s.ch);
        }
        let trimmed = scratch.trim();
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
                &mut scratch,
                cur_font_sz,
                cur_font_name,
                &mut words,
                &mut blank_fields,
            );
            continue;
        }
        // Standalone checkbox glyph immediately flushes surrounding text
        if is_checkbox_font_glyph(ch, &ch_obj.font_name) {
            flush_word(
                &mut cur_chars,
                &mut scratch,
                cur_font_sz,
                cur_font_name,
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
                &mut scratch,
                cur_font_sz,
                cur_font_name,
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
            cur_font_name = ch_obj.font_name.as_str();
        }
        prev_right = ch_obj.rect.right();
        prev_mid_y = mid_y;
    }

    flush_word(
        &mut cur_chars,
        &mut scratch,
        cur_font_sz,
        cur_font_name,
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
    let mut remove: Option<Vec<bool>> = None;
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
            let rem = remove.get_or_insert_with(|| vec![false; words.len()]);
            for r in &mut rem[i..=end] {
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
    if let Some(rem) = remove {
        let mut idx = 0;
        words.retain(|_| {
            let keep = !rem[idx];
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
    if words.len() < 2
        || !words
            .iter()
            .any(|w| w.text.ends_with('(') || w.text.ends_with('['))
    {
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

    // 1b. Direct Vector Karopapier Row-Stack Detection!
    // In Word/LibreOffice/Rnote Chemistry & Math worksheets, squared writing boxes are often
    // encoded as vertical stacks of contiguous multi-cell row paths (e.g. `419 x 14pt`, `segs=205`).
    // We finalize their bottom row right after `h_merged` is built so the final bottom grid row
    // (whose bottom border is a thin horizontal rule) is included at 100% full height!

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
    let mut v_merged = merge_vertical_lines(&v_lines);
    v_merged.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));

    // 1b. Direct Vector Karopapier Row-Stack Detection (extending to bottom border rule if present!)
    let karo_stacks = extract_karopapier_row_stacks(page_index, dig, &h_merged, &v_merged);
    box_fields.extend(karo_stacks);

    // 3. Detect EVERY individual table cell (and small 4-line checkboxes!) from intersecting H & V grid lines
    let grid_cands = detect_table_cells_from_lines(
        page_index,
        &h_merged,
        &v_merged,
        FieldSource::DetectedDigital,
    );

    // Keep standalone boxes ONLY if they are not already subdivided into grid cells
    let kept_boxes: Vec<FieldCandidate> = if grid_cands.is_empty() {
        box_fields
    } else {
        box_fields
            .into_iter()
            .filter(|bf| {
                let mut subdivided_or_dup = false;
                for tc in &grid_cands {
                    if !tc.field.rect.intersects(&bf.field.rect) {
                        continue;
                    }
                    let tc_in_bf = tc.field.rect.containment_in(&bf.field.rect);
                    if tc_in_bf >= 0.70 {
                        subdivided_or_dup = true;
                        break;
                    }
                }
                !subdivided_or_dup
            })
            .collect()
    };

    let mut out = Vec::with_capacity(checkbox_fields.len() + grid_cands.len() + kept_boxes.len());
    out.extend(checkbox_fields);
    out.extend(grid_cands);
    out.extend(kept_boxes);

    // 4. Standalone horizontal underlines (not part of any box or table grid) -> SingleLineText
    for hl in &h_merged {
        if hl.w < 16.0 {
            continue;
        }
        let v_lo = v_merged.partition_point(|vl| vl.x < hl.x - 5.0);
        let mut part_of_grid = false;
        for vl in &v_merged[v_lo..] {
            if vl.x > hl.right() + 5.0 {
                break;
            }
            if hl.y >= vl.y - 5.0 && hl.y <= vl.bottom() + 5.0 {
                part_of_grid = true;
                break;
            }
        }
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

/// Detects vertical stacks of vector Karopapier grid rows (e.g., contiguous `W x 11..18pt`
/// multi-cell paths with `segment_count >= 75`) and emits each stack as one full-width
/// `DrawingMathBox`, extending by one row height when the final row's bottom rule/ticks sit
/// right below the last multi-cell path.
fn extract_karopapier_row_stacks(
    page_index: usize,
    dig: &DigitalPageObjects,
    h_merged: &[Rect],
    v_merged: &[Rect],
) -> Vec<FieldCandidate> {
    let mut rows: Vec<Rect> = dig
        .paths
        .iter()
        .filter(|p| {
            p.segment_count >= 75
                && p.rect.w >= 110.0
                && (8.0..=22.0).contains(&p.rect.h)
        })
        .map(|p| p.rect)
        .collect();
    if rows.len() < 2 {
        return Vec::new();
    }
    rows.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));

    // Bucket rows sharing nearly identical (x, w) within 4pt
    let mut groups: Vec<Vec<Rect>> = Vec::new();
    for r in rows {
        if let Some(g) = groups.iter_mut().find(|g| {
            let ref_r = g[0];
            (ref_r.x - r.x).abs() <= 4.0 && (ref_r.w - r.w).abs() <= 4.0
        }) {
            g.push(r);
        } else {
            groups.push(vec![r]);
        }
    }

    let extend_last_row = |mut run_rect: Rect, row_h: f32| -> Rect {
        let expect_bot = run_rect.bottom() + row_h;
        // Check if a horizontal border rule sits at `expect_bot` OR multiple vertical grid ticks
        // extend down from `run_rect.bottom()` to `expect_bot`!
        let has_bot_rule = h_merged.iter().any(|hl| {
            (hl.y - expect_bot).abs() <= 3.5
                && hl.x <= run_rect.x + 12.0
                && hl.right() >= run_rect.right() - 12.0
        });
        let has_bot_ticks = if has_bot_rule {
            true
        } else {
            let tick_cnt = v_merged
                .iter()
                .filter(|vl| {
                    vl.x >= run_rect.x - 4.0
                        && vl.x <= run_rect.right() + 4.0
                        && vl.y <= run_rect.bottom() + 3.0
                        && vl.bottom() >= expect_bot - 3.5
                })
                .count();
            tick_cnt >= 3
        };
        if has_bot_ticks {
            run_rect.h += row_h;
        }
        run_rect
    };

    let mut out = Vec::new();
    for mut g in groups {
        if g.len() < 2 {
            continue;
        }
        g.sort_by(|a, b| a.y.total_cmp(&b.y));
        let row_h = g[0].h;
        let mut run_rect = g[0];
        let mut run_count = 1usize;
        for r in &g[1..] {
            if r.y <= run_rect.bottom() + 4.0 && (r.h - row_h).abs() <= 3.5 {
                run_rect = run_rect.union(r);
                run_count += 1;
            } else {
                if run_count >= 2 && run_rect.h >= 24.0 {
                    let full_r = extend_last_row(run_rect, row_h);
                    out.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            full_r,
                            FieldType::DrawingMathBox,
                            FieldSource::DetectedDigital,
                        ),
                        origin: CandidateOrigin::PathBox,
                        table_row: None,
                    });
                }
                run_rect = *r;
                run_count = 1;
            }
        }
        if run_count >= 2 && run_rect.h >= 24.0 {
            let full_r = extend_last_row(run_rect, row_h);
            out.push(FieldCandidate {
                field: FillableField::new(
                    page_index,
                    full_r,
                    FieldType::DrawingMathBox,
                    FieldSource::DetectedDigital,
                ),
                origin: CandidateOrigin::PathBox,
                table_row: None,
            });
        }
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

#[derive(Clone, Copy)]
struct RawCell {
    rect: Rect,
    ftype: FieldType,
    origin: CandidateOrigin,
    table_row: Option<(usize, usize)>,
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
    ys.sort_by(|a, b| a.total_cmp(b));
    let ys = cluster_coords(&ys, 4.0);

    let mut xs: Vec<f32> = v_lines.iter().map(|l| l.x).collect();
    xs.sort_by(|a, b| a.total_cmp(b));
    let xs = cluster_coords(&xs, 4.0);

    if ys.len() < 2 || xs.len() < 2 {
        return Vec::new();
    }

    // Bucket h_lines by clustered Y index with prefix-max right endpoints for O(1)/O(log k) queries.
    let mut h_buckets: Vec<Vec<(f32, f32)>> = vec![Vec::new(); ys.len()];
    for h in h_lines {
        let lo = ys.partition_point(|&cy| cy < h.y - 5.0);
        for yi in lo..ys.len() {
            if ys[yi] > h.y + 5.0 {
                break;
            }
            h_buckets[yi].push((h.x, h.right()));
        }
    }
    for b in &mut h_buckets {
        b.sort_by(|a, c| a.0.total_cmp(&c.0).then_with(|| a.1.total_cmp(&c.1)));
        let mut max_r = f32::NEG_INFINITY;
        for seg in b.iter_mut() {
            if seg.1 > max_r {
                max_r = seg.1;
            } else {
                seg.1 = max_r;
            }
        }
    }

    // Bucket v_lines by clustered X index with prefix-max bottom endpoints for O(1)/O(log k) queries.
    let mut v_buckets: Vec<Vec<(f32, f32)>> = vec![Vec::new(); xs.len()];
    for v in v_lines {
        let lo = xs.partition_point(|&cx| cx < v.x - 5.0);
        for xi in lo..xs.len() {
            if xs[xi] > v.x + 5.0 {
                break;
            }
            v_buckets[xi].push((v.y, v.bottom()));
        }
    }
    for b in &mut v_buckets {
        b.sort_by(|a, c| a.0.total_cmp(&c.0).then_with(|| a.1.total_cmp(&c.1)));
        let mut max_b = f32::NEG_INFINITY;
        for seg in b.iter_mut() {
            if seg.1 > max_b {
                max_b = seg.1;
            } else {
                seg.1 = max_b;
            }
        }
    }

    let has_h_idx = |yi: usize, x0: f32, x1: f32| -> bool {
        let b = &h_buckets[yi];
        if b.is_empty() {
            return false;
        }
        let limit = x0 + 6.0;
        let need = x1 - 6.0;
        let hi = if b.len() <= 8 {
            let mut k = 0;
            while k < b.len() && b[k].0 <= limit {
                k += 1;
            }
            k
        } else {
            b.partition_point(|s| s.0 <= limit)
        };
        hi > 0 && b[hi - 1].1 >= need
    };

    let v_max_bottom = |xi: usize, y0: f32| -> f32 {
        let b = &v_buckets[xi];
        if b.is_empty() {
            return f32::NEG_INFINITY;
        }
        let limit = y0 + 6.0;
        let hi = if b.len() <= 8 {
            let mut k = 0;
            while k < b.len() && b[k].0 <= limit {
                k += 1;
            }
            k
        } else {
            b.partition_point(|s| s.0 <= limit)
        };
        if hi > 0 {
            b[hi - 1].1
        } else {
            f32::NEG_INFINITY
        }
    };

    let mut raw_cells: Vec<RawCell> = Vec::new();
    let mut cur_xs: Vec<(f32, f32)> = Vec::with_capacity(xs.len());
    let mut pair_closed: Vec<bool> = Vec::with_capacity(xs.len());

    for i in 0..ys.len() - 1 {
        if h_buckets[i].is_empty() {
            continue;
        }
        let y0 = ys[i];
        let min_y1 = ys[i + 1];

        cur_xs.clear();
        for (xi, &x) in xs.iter().enumerate() {
            let max_bot = v_max_bottom(xi, y0);
            if max_bot >= min_y1 - 6.0 {
                cur_xs.push((x, max_bot));
            }
        }
        if cur_xs.len() < 2 {
            continue;
        }

        pair_closed.clear();
        for p in 0..(cur_xs.len() - 1) {
            let x0 = cur_xs[p].0;
            let x1 = cur_xs[p + 1].0;
            let has_top = (x1 - x0) >= 7.0 && has_h_idx(i, x0, x1);
            pair_closed.push(!has_top);
        }

        for j in (i + 1)..ys.len() {
            let y1 = ys[j];
            let prev_len = cur_xs.len();
            cur_xs.retain(|&(_, max_bot)| max_bot >= y1 - 6.0);
            if cur_xs.len() < 2 {
                break;
            }
            if cur_xs.len() != prev_len {
                pair_closed.clear();
                for p in 0..(cur_xs.len() - 1) {
                    let x0 = cur_xs[p].0;
                    let x1 = cur_xs[p + 1].0;
                    let has_top = (x1 - x0) >= 7.0 && has_h_idx(i, x0, x1);
                    let has_inner = has_top && ((i + 1)..j).any(|k| has_h_idx(k, x0, x1));
                    pair_closed.push(!has_top || has_inner);
                }
            }

            if h_buckets[j].is_empty() {
                continue;
            }

            let band_h = y1 - y0;
            let x_span_first = cur_xs[0].0;
            let x_span_last = cur_xs[cur_xs.len() - 1].0;

            if band_h < 7.0 {
                if has_h_idx(j, x_span_first, x_span_last) {
                    break;
                }
                for p in 0..(cur_xs.len() - 1) {
                    if !pair_closed[p] && has_h_idx(j, cur_xs[p].0, cur_xs[p + 1].0) {
                        pair_closed[p] = true;
                    }
                }
                continue;
            }

            let active_len = cur_xs.len();
            let is_multi_col = active_len >= 3;
            for p in 0..(active_len - 1) {
                if pair_closed[p] {
                    continue;
                }
                let x0 = cur_xs[p].0;
                let x1 = cur_xs[p + 1].0;
                if !has_h_idx(j, x0, x1) {
                    continue;
                }
                // First matching h_line closes (i, x0, x1) for all subsequent j' > j!
                pair_closed[p] = true;

                let cell_w = x1 - x0;
                // Small closed square (7..=24pt) with 2 vertical edges -> Checkbox
                if active_len == 2 && cell_w <= 24.0 && band_h <= 24.0 {
                    let ratio = cell_w / band_h;
                    if (0.75..=1.35).contains(&ratio) {
                        raw_cells.push(RawCell {
                            rect: Rect::new(x0, y0, cell_w, band_h),
                            ftype: FieldType::Checkbox,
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
                raw_cells.push(RawCell {
                    rect,
                    ftype,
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

            // A single horizontal line at ys[j] spanning [cur_xs.first, cur_xs.last] guarantees
            // has_inner_h == true for every future j' > j (even if cur_xs shrinks) -> stop scanning!
            if has_h_idx(j, x_span_first, x_span_last) {
                break;
            }
        }
    }

    // Group, collapse Karopapier grids, and drop micro-cells on lightweight Copy RawCells
    // BEFORE hashing SHA-256 FieldIds or allocating FillableFields!
    assign_table_groups_raw(&mut raw_cells);
    collapse_karopapier_grids_raw(source, &mut raw_cells);
    raw_cells.retain(|c| {
        if c.origin == CandidateOrigin::TableGrid {
            c.rect.w >= 20.0 && c.rect.h >= 13.5
        } else {
            true
        }
    });

    raw_cells
        .into_iter()
        .map(|c| FieldCandidate {
            field: FillableField::new(page_index, c.rect, c.ftype, source),
            origin: c.origin,
            table_row: c.table_row,
        })
        .collect()
}

/// Collapses dense squared graph-paper / Karopapier writing grids (e.g., >= 16 tiny uniform cells
/// with median width <= 38pt and median height <= 24pt, common in Swiss/German math & physics
/// handouts) into a single `DrawingMathBox` instead of hundreds of unusable micro-cells.
fn collapse_karopapier_grids_raw(source: FieldSource, cells: &mut Vec<RawCell>) {
    let max_gid = cells
        .iter()
        .filter_map(|c| c.table_row.map(|(g, _)| g))
        .max()
        .unwrap_or(0);
    if max_gid == 0 {
        return;
    }

    let mut group_ws: Vec<Vec<f32>> = vec![Vec::new(); max_gid + 1];
    let mut group_hs: Vec<Vec<f32>> = vec![Vec::new(); max_gid + 1];
    let mut group_bbox: Vec<Option<Rect>> = vec![None; max_gid + 1];

    for c in cells.iter() {
        if let Some((g, _)) = c.table_row {
            if g > 0 && g <= max_gid {
                group_ws[g].push(c.rect.w);
                group_hs[g].push(c.rect.h);
                group_bbox[g] = Some(match group_bbox[g] {
                    Some(b) => b.union(&c.rect),
                    None => c.rect,
                });
            }
        }
    }

    let mut collapsed = vec![false; max_gid + 1];
    let mut collapse_bboxes: Vec<Rect> = Vec::new();
    for gid in 1..=max_gid {
        let ws = &mut group_ws[gid];
        let hs = &mut group_hs[gid];
        if ws.len() >= 10 {
            let mid = ws.len() / 2;
            let (_, &mut med_w, _) = ws.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            let (_, &mut med_h, _) = hs.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            // Collapse either classic uniform Karopapier (<= 38x24pt) OR scanned/broken Karopapier
            // where vertical lines drop out leaving many ultra-short <= 15pt rows!
            let is_karopapier = (med_w <= 38.0 && med_h <= 24.0)
                || (ws.len() >= 16 && med_h <= 15.5 && med_w <= 115.0);
            if is_karopapier {
                if let Some(b) = group_bbox[gid] {
                    collapsed[gid] = true;
                    collapse_bboxes.push(b);
                }
            }
        }
    }

    if collapse_bboxes.is_empty() {
        return;
    }

    // Stitch horizontally split Karopapier fragments caused by 1-2 dropped thin grid columns
    // (same Y-span within 8pt, horizontal gap <= 42pt)!
    collapse_bboxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
    let mut stitched: Vec<Rect> = Vec::with_capacity(collapse_bboxes.len());
    for b in collapse_bboxes {
        if let Some(existing) = stitched.iter_mut().find(|e| {
            (e.y - b.y).abs() <= 8.0
                && (e.bottom() - b.bottom()).abs() <= 8.0
                && b.x <= e.right() + 42.0
                && b.right() >= e.x - 42.0
        }) {
            *existing = existing.union(&b);
        } else {
            stitched.push(b);
        }
    }

    cells.retain(|c| !c.table_row.is_some_and(|(g, _)| g <= max_gid && collapsed[g]));
    let origin = if source == FieldSource::DetectedOcr {
        CandidateOrigin::CvBox
    } else {
        CandidateOrigin::PathBox
    };
    for bbox in stitched {
        cells.push(RawCell {
            rect: bbox,
            ftype: FieldType::DrawingMathBox,
            origin,
            table_row: None,
        });
    }
}

fn assign_table_groups_raw(cells: &mut [RawCell]) {
    let mut table_indices: Vec<usize> = cells
        .iter()
        .enumerate()
        .filter(|(_, c)| c.origin == CandidateOrigin::TableGrid)
        .map(|(i, _)| i)
        .collect();
    let m = table_indices.len();
    if m == 0 {
        return;
    }

    // Sort by (rect.y, rect.x) so spatial sweep only inspects overlapping Y bands (O(C log C)).
    table_indices.sort_by(|&a, &b| {
        cells[a]
            .rect
            .y
            .total_cmp(&cells[b].rect.y)
            .then_with(|| cells[a].rect.x.total_cmp(&cells[b].rect.x))
    });

    let mut parent: Vec<usize> = (0..m).collect();
    let mut rank: Vec<u8> = vec![0; m];
    fn uf_find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    fn uf_union(p: &mut [usize], r: &mut [u8], a: usize, b: usize) {
        let ra = uf_find(p, a);
        let rb = uf_find(p, b);
        if ra == rb {
            return;
        }
        if r[ra] < r[rb] {
            p[ra] = rb;
        } else if r[ra] > r[rb] {
            p[rb] = ra;
        } else {
            p[rb] = ra;
            r[ra] = r[ra].saturating_add(1);
        }
    }

    for a in 0..m {
        let ra = cells[table_indices[a]].rect;
        let max_y = ra.bottom() + 6.0;
        let min_x = ra.x - 6.0;
        let max_x = ra.right() + 6.0;
        for b in (a + 1)..m {
            let rb = cells[table_indices[b]].rect;
            if rb.y > max_y {
                break;
            }
            if rb.x <= max_x && rb.right() >= min_x {
                uf_union(&mut parent, &mut rank, a, b);
            }
        }
    }

    // Assign compact 1-based group IDs and bucket cell indices per group in one O(C) pass.
    let mut root_to_gid = vec![0usize; m];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for k in 0..m {
        let root = uf_find(&mut parent, k);
        let gid = if root_to_gid[root] == 0 {
            let g = groups.len() + 1;
            root_to_gid[root] = g;
            groups.push(Vec::new());
            g
        } else {
            root_to_gid[root]
        };
        groups[gid - 1].push(table_indices[k]);
    }

    // Normalize per-group row index (0 = top row of that table) using O(log R) binary search.
    let mut row_ys: Vec<f32> = Vec::new();
    for (g0, members) in groups.iter().enumerate() {
        let gid = g0 + 1;
        row_ys.clear();
        row_ys.extend(members.iter().map(|&idx| cells[idx].rect.y));
        row_ys.sort_by(|a, b| a.total_cmp(b));
        let clustered = cluster_coords(&row_ys, 5.0);
        for &idx in members {
            let y = cells[idx].rect.y;
            let pos = clustered.partition_point(|&ry| ry < y);
            let r_idx = if pos == 0 {
                0
            } else if pos >= clustered.len() {
                clustered.len() - 1
            } else if (y - clustered[pos - 1]).abs() <= (clustered[pos] - y).abs() {
                pos - 1
            } else {
                pos
            };
            cells[idx].table_row = Some((gid, r_idx));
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
                if r.w >= 16.0 && r.h <= 6.5 {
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
        let mut v_lines = merge_vertical_lines(&v_raw);
        v_lines.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));

        let table_cells =
            detect_table_cells_from_lines(page_index, &h_lines, &v_lines, FieldSource::DetectedOcr);
        let has_table = !table_cells.is_empty();
        fields.extend(table_cells);

        for hl in &h_lines {
            if hl.w < 16.0 {
                continue;
            }
            if has_table {
                let v_lo = v_lines.partition_point(|vl| vl.x < hl.x - 10.0);
                let mut part_of_grid = false;
                for vl in &v_lines[v_lo..] {
                    if vl.x > hl.right() + 10.0 {
                        break;
                    }
                    if hl.y >= vl.y - 10.0 && hl.y <= vl.bottom() + 10.0 {
                        part_of_grid = true;
                        break;
                    }
                }
                if part_of_grid {
                    continue;
                }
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
                if r.w >= 20.0 {
                    let h = 16.0_f32;
                    fields.push(FieldCandidate {
                        field: FillableField::new(
                            page_index,
                            Rect::new(r.x, (r.bottom() - h + 2.0).max(0.0), r.w, h),
                            FieldType::SingleLineText,
                            FieldSource::DetectedOcr,
                        ),
                        origin: CandidateOrigin::TextBlankRun,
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

/// Detects Rnote-exported PDF pages where original A4/Letter sheets are embedded as large
/// white filled sheet rectangles (`w >= 320pt, h >= 400pt`) inside an expanded infinite-canvas
/// page (`page_w` and/or `page_h` significantly larger than the embedded sheet union).
fn detect_rnote_sheet_bounds(
    dig: &DigitalPageObjects,
    page_w: f32,
    page_h: f32,
) -> Option<Rect> {
    let mut sheet_union: Option<Rect> = None;
    for p in &dig.paths {
        if p.has_fill
            && !p.has_stroke
            && !p.is_light_fill
            && p.segment_count <= 6
            && p.rect.w >= 320.0
            && p.rect.h >= 400.0
            && (p.rect.w < page_w * 0.85 || p.rect.h < page_h * 0.85)
        {
            let clamped = Rect::from_ltrb(
                p.rect.x.clamp(0.0, page_w),
                p.rect.y.clamp(0.0, page_h),
                p.rect.right().clamp(0.0, page_w),
                p.rect.bottom().clamp(0.0, page_h),
            );
            if clamped.w >= 260.0 && clamped.h >= 80.0 {
                sheet_union = Some(match sheet_union {
                    Some(u) => u.union(&clamped),
                    None => clamped,
                });
            }
        }
    }
    let su = sheet_union?;
    if (page_w - su.right()) >= 140.0 || (page_h - su.bottom()) >= 140.0 {
        Some(su)
    } else {
        None
    }
}

/// Scans Rnote's right-side and/or bottom infinite-canvas workspace as ONE unified writable
/// `DrawingMathBox` per region instead of fragmented micro-cells or empty space.
fn unify_rnote_infinite_canvas(
    page_index: usize,
    page_w: f32,
    page_h: f32,
    sheet_union: Rect,
    filtered: &mut Vec<FieldCandidate>,
) {
    let pad = 8.0_f32;
    let mut canvas_regions: Vec<Rect> = Vec::new();

    // Right-side infinite canvas spanning full page height
    let right_x0 = (sheet_union.right() + pad).min(page_w);
    if page_w - right_x0 >= 140.0 && page_h - pad * 2.0 >= 140.0 {
        canvas_regions.push(Rect::from_ltrb(right_x0, pad, page_w - pad, page_h - pad));
    }

    // Bottom infinite canvas directly beneath the last embedded sheet (left side)
    let bot_y0 = (sheet_union.bottom() + pad).min(page_h);
    let left_x1 = (sheet_union.right() - pad).max(pad);
    if page_h - bot_y0 >= 140.0 && left_x1 - pad >= 140.0 {
        canvas_regions.push(Rect::from_ltrb(pad, bot_y0, left_x1, page_h - pad));
    }

    if canvas_regions.is_empty() {
        return;
    }

    // Strip tiny fragmented grid cells / stray specks inside the infinite-canvas workspace
    filtered.retain(|c| {
        !canvas_regions
            .iter()
            .any(|cr| c.field.rect.containment_in(cr) > 0.50)
    });

    for cr in canvas_regions {
        let mut f = FillableField::new(
            page_index,
            cr,
            FieldType::DrawingMathBox,
            FieldSource::DetectedDigital,
        );
        f.label = Some("Canvas".to_string());
        filtered.push(FieldCandidate {
            field: f,
            origin: CandidateOrigin::PathBox,
            table_row: None,
        });
    }
}

/// Extracts deduplicated embedded images/figures from PDFium image objects and attaches nearby
/// figure captions (e.g., `"Abb. 1:"`, `"Figure 2:"`, or adjacent descriptive lines).
fn extract_detected_images(
    page_index: usize,
    page_w: f32,
    page_h: f32,
    rnote_sheet_union: Option<Rect>,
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

    // Build coarse text lines sorted by rect.y for O(log L) caption attachment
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
    text_lines.sort_by(|a, b| a.0.y.total_cmp(&b.0.y).then_with(|| a.0.x.total_cmp(&b.0.x)));
    let max_lh = text_lines.iter().map(|(r, _)| r.h).fold(0.0_f32, f32::max);

    raw.into_iter()
        .enumerate()
        .map(|(idx, (rect, pw, ph))| {
            let ref_area = if let Some(su) = rnote_sheet_union {
                if rect.containment_in(&su) > 0.70 {
                    (su.w * su.h.min(820.0)).max(1.0)
                } else {
                    page_area
                }
            } else {
                page_area
            };
            let is_full_page_scan = (rect.w * rect.h) >= ref_area * 0.60;
            let caption = if is_full_page_scan {
                None
            } else {
                // Prefer caption directly below image (within 36pt), else directly above (within 28pt)
                let below_lo = text_lines.partition_point(|(lr, _)| lr.y < rect.bottom() - 4.0);
                let mut below: Option<&(Rect, String)> = None;
                for cand in &text_lines[below_lo..] {
                    let lr = cand.0;
                    if lr.y > rect.bottom() + 36.0 {
                        break;
                    }
                    if lr.right() >= rect.x - 16.0 && lr.x <= rect.right() + 16.0 {
                        let better = match below {
                            None => true,
                            Some(cur) => {
                                let a_cap = is_caption_like(&cand.1);
                                let b_cap = is_caption_like(&cur.1);
                                a_cap > b_cap
                                    || (a_cap == b_cap
                                        && (lr.y - rect.bottom()) < (cur.0.y - rect.bottom()))
                            }
                        };
                        if better {
                            below = Some(cand);
                        }
                    }
                }
                let picked = below.or_else(|| {
                    let above_lo = text_lines
                        .partition_point(|(lr, _)| lr.y < rect.y - 28.0 - max_lh);
                    let mut best_above: Option<&(Rect, String)> = None;
                    for cand in &text_lines[above_lo..] {
                        let lr = cand.0;
                        if lr.y > rect.y + 4.0 {
                            break;
                        }
                        if lr.bottom() <= rect.y + 4.0
                            && rect.y - lr.bottom() <= 28.0
                            && lr.right() >= rect.x - 16.0
                            && lr.x <= rect.right() + 16.0
                        {
                            let better = match best_above {
                                None => true,
                                Some(cur) => (rect.y - lr.bottom()) < (rect.y - cur.0.bottom()),
                            };
                            if better {
                                best_above = Some(cand);
                            }
                        }
                    }
                    best_above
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
    if candidates.is_empty() {
        return candidates;
    }
    let figures: Vec<&DetectedImage> = detected_images
        .iter()
        .filter(|img| !img.is_full_page_scan)
        .collect();

    if words.is_empty() && figures.is_empty() {
        return candidates;
    }

    // Pre-sort word references by Y for O(log W) vertical window queries
    let mut y_words: Vec<&OcrWord> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    y_words.sort_by(|a, b| a.rect.y.total_cmp(&b.rect.y).then_with(|| a.rect.x.total_cmp(&b.rect.x)));
    let max_wh = y_words.iter().map(|w| w.rect.h).fold(0.0_f32, f32::max);

    // Identify multi-row table header rows in a single O(C) pass
    let max_gid = candidates
        .iter()
        .filter_map(|c| c.table_row.map(|(g, _)| g))
        .max()
        .unwrap_or(0);
    let mut is_header_group = vec![false; max_gid + 1];
    if max_gid > 0 {
        // (max_row, row0_total, row0_with_text)
        let mut stats = vec![(0usize, 0usize, 0usize); max_gid + 1];
        for c in &candidates {
            if let Some((g, r)) = c.table_row {
                if g > 0 && g <= max_gid {
                    let st = &mut stats[g];
                    if r > st.0 {
                        st.0 = r;
                    }
                    if r == 0 {
                        st.1 += 1;
                        if has_word_in_rect(&y_words, max_wh, c.field.rect, 1.5) {
                            st.2 += 1;
                        }
                    }
                }
            }
        }
        for gid in 1..=max_gid {
            let (max_row, row0_total, row0_with_text) = stats[gid];
            if max_row >= 1 && row0_total >= 2 && row0_with_text * 10 >= row0_total * 6 {
                is_header_group[gid] = true;
            }
        }
    }

    // Pre-collect inline horizontal line candidates so boxes that contain multiple inline
    // fill-in-the-blank underlines (like a Chemistry "Merke:" green box with `Kw = ___ = ___`)
    // are recognized as structured text-with-blanks rather than one giant empty drawing box!
    let inline_line_rects: Vec<Rect> = candidates
        .iter()
        .filter(|c| {
            matches!(
                c.origin,
                CandidateOrigin::PathLine | CandidateOrigin::CvLine | CandidateOrigin::TextBlankRun
            ) && c.field.field_type == FieldType::SingleLineText
                && c.field.rect.w >= 14.0
                && c.field.rect.w <= 220.0
        })
        .map(|c| c.field.rect)
        .collect();

    // Pre-collect vector Karopapier stacks (`DrawingMathBox` from `PathBox`) so partial CV
    // right-margin stubs inside an already-annotated vector Karopapier box are suppressed!
    let vector_karo_rects: Vec<Rect> = candidates
        .iter()
        .filter(|c| {
            c.origin == CandidateOrigin::PathBox
                && c.field.field_type == FieldType::DrawingMathBox
                && c.field.rect.w >= 110.0
        })
        .map(|c| c.field.rect)
        .collect();

    // Track rejected multi-line / inline-blank shaded boxes so their inner shaded row strips
    // (like `Merke:` row inside a green card) are rejected cleanly too!
    let mut rejected_shaded_containers: Vec<Rect> = Vec::new();
    let mut out = Vec::with_capacity(candidates.len());
    let mut word_buf: Vec<&OcrWord> = Vec::with_capacity(16);
    let mut below_buf: Vec<&OcrWord> = Vec::with_capacity(16);
    let mut row_ys_buf: Vec<f32> = Vec::with_capacity(16);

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
            && is_toc_dot_leader(cand.field.rect, &y_words, max_wh, page_w)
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
                let r = cand.field.rect;
                let lo = y_words.partition_point(|w| w.rect.y < r.y - max_wh);
                let mut inside_word = false;
                for w in &y_words[lo..] {
                    if w.rect.y > r.bottom() {
                        break;
                    }
                    if w.text.chars().any(|ch| ch.is_alphanumeric())
                        && r.containment_in(&w.rect) > 0.55
                    {
                        inside_word = true;
                        break;
                    }
                }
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
            if gid <= max_gid && is_header_group[gid] {
                continue;
            }
        }

        match cand.origin {
            CandidateOrigin::PathLine | CandidateOrigin::CvLine => {
                let r = cand.field.rect;
                let line_y = r.bottom() - 2.0;

                // Reject short horizontal specks (< 30pt for PathLine, < 52pt for CvLine) UNLESS
                // they sit cleanly inline beside printed text on the same baseline (e.g. `[H3O+] ___ [OH-]`
                // or `Kw = ____` or `einen ____ dar`)!
                let short_thresh = if cand.origin == CandidateOrigin::CvLine {
                    52.0
                } else {
                    30.0
                };
                if r.w < short_thresh {
                    let lo = y_words.partition_point(|w| w.rect.y < line_y - 10.0 - max_wh);
                    let mut has_left_inline = false;
                    let mut has_right_inline = false;
                    let mut has_colon_eq = false;
                    for w in &y_words[lo..] {
                        if w.rect.y > line_y + 10.0 {
                            break;
                        }
                        // Strictly baseline-aligned (rejects mid-height chemical arrows `⇌`, `→`, dashes!)
                        let on_baseline =
                            line_y >= w.rect.bottom() - 3.0 && line_y <= w.rect.bottom() + 4.0;
                        if !on_baseline {
                            continue;
                        }
                        if w.rect.right() <= r.x + 6.0 && r.x - w.rect.right() <= 26.0 {
                            has_left_inline = true;
                            if w.text.ends_with(':') || w.text.ends_with('=') {
                                has_colon_eq = true;
                            }
                        }
                        if w.rect.x >= r.right() - 6.0 && w.rect.x - r.right() <= 26.0 {
                            has_right_inline = true;
                        }
                    }
                    if !(has_colon_eq || (has_left_inline && has_right_inline)) {
                        continue;
                    }
                }

                // Reject full-width decorative header/footer divider rules (e.g. LaTeX fancyhdr rules)
                let is_header_footer_band = line_y < page_h * 0.11 || line_y > page_h * 0.88;
                if is_header_footer_band && r.w > page_w * 0.65 {
                    let lo = y_words.partition_point(|w| w.rect.y < line_y - 8.0 - max_wh);
                    let mut has_left_form_label = false;
                    for w in &y_words[lo..] {
                        if w.rect.y > line_y + 8.0 {
                            break;
                        }
                        if (w.rect.bottom() - line_y).abs() <= 8.0
                            && w.rect.right() <= r.x + 4.0
                            && r.x - w.rect.right() <= 60.0
                            && (w.text.ends_with(':') || w.text.ends_with('='))
                        {
                            has_left_form_label = true;
                            break;
                        }
                    }
                    if !has_left_form_label {
                        continue;
                    }
                }

                // Check words sitting directly on top of the underline
                let band = Rect::new(r.x, (line_y - 16.0).max(0.0), r.w, 17.0);
                words_overlapping_band_into(&y_words, max_wh, band, &mut word_buf);
                if !word_buf.is_empty() {
                    let cov = horizontal_coverage(r.x, r.right(), &word_buf);
                    if cov > 0.35 {
                        // Underlined heading, hyperlink, or rule right below a title line
                        continue;
                    }
                    // Check for math fraction bar: words closely above AND closely below a short/medium line
                    if r.w <= 180.0 {
                        let below_band = Rect::new(r.x, line_y + 1.0, r.w, 13.0);
                        words_overlapping_band_into(&y_words, max_wh, below_band, &mut below_buf);
                        if !below_buf.is_empty()
                            && horizontal_coverage(r.x, r.right(), &below_buf) > 0.25
                        {
                            continue;
                        }
                    }
                    // If words only intrude on the left prefix of the line, trim start past them
                    let max_left_intruder = word_buf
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
                words_in_rect_into(&y_words, max_wh, r, 1.5, &mut word_buf);
                if word_buf.is_empty() {
                    out.push(cand);
                    continue;
                }
                let cov = horizontal_coverage(r.x, r.right(), &word_buf);
                let text_right = word_buf
                    .iter()
                    .map(|w| w.rect.right())
                    .fold(r.x, f32::max);
                let text_bottom = word_buf
                    .iter()
                    .map(|w| w.rect.bottom())
                    .fold(r.y, f32::max);
                let char_len: usize = word_buf.iter().map(|w| w.text.chars().count()).sum();
                let right_blank = r.right() - text_right;
                let bottom_blank = r.bottom() - text_bottom;

                let is_prompt_prefix = word_buf
                    .iter()
                    .rev()
                    .find(|w| !w.text.trim().is_empty())
                    .is_some_and(|w| {
                        let t = w.text.trim();
                        t.ends_with(':') || t.ends_with('=')
                    });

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
                    && is_prompt_prefix
                {
                    // Tall form-grid cell with tiny top-left `Prompt:` caption + clear writable area below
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
                // Suppress partial CV Karopapier stubs sitting inside a larger full-width vector
                // Karopapier box (e.g. unwritten right margin when left side already has handwriting!)
                if cand.origin == CandidateOrigin::CvBox
                    && vector_karo_rects.iter().any(|kr| {
                        r.w < kr.w * 0.70 && r.containment_in(kr) > 0.65
                    })
                {
                    continue;
                }
                words_in_rect_into(&y_words, max_wh, r, 2.0, &mut word_buf);
                if word_buf.is_empty() {
                    // Reject empty outer boxes that actually enclose >= 2 distinct inline blank
                    // lines (e.g. a shaded fill-in-the-blank card), so the inner blanks survive!
                    let inner_blanks = inline_line_rects
                        .iter()
                        .filter(|lr| lr.containment_in(&r) > 0.75)
                        .count();
                    if inner_blanks >= 2 && cand.origin == CandidateOrigin::ShadedBox {
                        rejected_shaded_containers.push(r);
                        continue;
                    }
                    out.push(cand);
                    continue;
                }

                // Count distinct text rows inside the box
                row_ys_buf.clear();
                row_ys_buf.extend(word_buf.iter().map(|w| w.rect.center().y));
                row_ys_buf.sort_by(|a, b| a.total_cmp(b));
                let rows = cluster_coords(&row_ys_buf, 7.0);
                let text_bottom = word_buf
                    .iter()
                    .map(|w| w.rect.bottom())
                    .fold(r.y, f32::max);
                let text_right = word_buf
                    .iter()
                    .map(|w| w.rect.right())
                    .fold(r.x, f32::max);
                let cov = horizontal_coverage(r.x, r.right(), &word_buf);

                // If a box contains >= 2 inline fill-in-the-blank lines AND printed text (like a
                // Chemistry "Merke:" green box with `Kw = ___ = ___`), reject the outer box so
                // every individual inline blank inside it is detected cleanly!
                let inner_blanks = inline_line_rects
                    .iter()
                    .filter(|lr| lr.containment_in(&r) > 0.75)
                    .count();
                if inner_blanks >= 2 {
                    if cand.origin == CandidateOrigin::ShadedBox {
                        rejected_shaded_containers.push(r);
                    }
                    continue;
                }

                // Box filled with a paragraph / multi-line instructions -> reject callout box!
                if rows.len() >= 2 && (text_bottom - r.y) > r.h * 0.28 {
                    if cand.origin == CandidateOrigin::ShadedBox {
                        rejected_shaded_containers.push(r);
                    }
                    continue;
                }
                if rows.len() >= 3 {
                    if cand.origin == CandidateOrigin::ShadedBox {
                        rejected_shaded_containers.push(r);
                    }
                    continue;
                }

                // Tall box (including green/tinted definition boxes!) with a 1-line prompt at the
                // top (e.g. "Definition von Autoprotolyse:" or "Show your work:") + large blank area below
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
                } else if cand.origin == CandidateOrigin::ShadedBox {
                    // Single-row shaded banner/header strip with printed text (e.g. `Merke:`, `Hinweis:`) -> reject!
                    if cov > 0.22 || !word_buf.is_empty() {
                        continue;
                    }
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

    // Remove inner shaded sub-row strips that sit inside a rejected shaded text/blank card
    if !rejected_shaded_containers.is_empty() {
        out.retain(|c| {
            !(c.origin == CandidateOrigin::ShadedBox
                && rejected_shaded_containers
                    .iter()
                    .any(|outer| c.field.rect.containment_in(outer) > 0.80))
        });
    }

    out
}

fn has_word_in_rect(y_sorted: &[&OcrWord], max_wh: f32, rect: Rect, inset: f32) -> bool {
    let inner = Rect::from_ltrb(
        rect.x + inset,
        rect.y + inset,
        (rect.right() - inset).max(rect.x + inset),
        (rect.bottom() - inset).max(rect.y + inset),
    );
    let lo = y_sorted.partition_point(|w| w.rect.y < inner.y - max_wh);
    for w in &y_sorted[lo..] {
        if w.rect.y > inner.bottom() {
            break;
        }
        if inner.contains_point(w.rect.center()) {
            return true;
        }
    }
    false
}

fn words_in_rect_into<'a>(
    y_sorted: &[&'a OcrWord],
    max_wh: f32,
    rect: Rect,
    inset: f32,
    out: &mut Vec<&'a OcrWord>,
) {
    out.clear();
    let inner = Rect::from_ltrb(
        rect.x + inset,
        rect.y + inset,
        (rect.right() - inset).max(rect.x + inset),
        (rect.bottom() - inset).max(rect.y + inset),
    );
    let lo = y_sorted.partition_point(|w| w.rect.y < inner.y - max_wh);
    for w in &y_sorted[lo..] {
        if w.rect.y > inner.bottom() {
            break;
        }
        let c = w.rect.center();
        if inner.contains_point(c) {
            out.push(*w);
        }
    }
}

fn words_overlapping_band_into<'a>(
    y_sorted: &[&'a OcrWord],
    max_wh: f32,
    band: Rect,
    out: &mut Vec<&'a OcrWord>,
) {
    out.clear();
    let lo = y_sorted.partition_point(|w| w.rect.y < band.y - max_wh);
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
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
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

fn is_toc_dot_leader(rect: Rect, y_words: &[&OcrWord], max_wh: f32, page_w: f32) -> bool {
    let mid_y = rect.center().y;
    let lo = y_words.partition_point(|w| w.rect.y < mid_y - 8.0 - max_wh * 0.5);
    let mut end = lo;
    while end < y_words.len() && y_words[end].rect.y <= mid_y + 8.0 {
        end += 1;
    }
    let band = &y_words[lo..end];

    // Must have a heading/label on the left (not ending with `:`/`=`) AND a short standalone
    // page number directly to the right (with no `/` or unit following it).
    let right_num = band.iter().find(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.x >= rect.right() - 2.0
            && w.rect.x - rect.right() <= 85.0
            && is_page_number_token(&w.text)
    });
    let Some(num_word) = right_num else {
        return false;
    };
    let has_trailing_after_num = band.iter().any(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.x > num_word.rect.right() + 1.0
            && w.rect.x - num_word.rect.right() <= 60.0
    });
    if has_trailing_after_num {
        return false;
    }
    let _ = page_w;
    band.iter().any(|w| {
        (w.rect.center().y - mid_y).abs() <= 8.0
            && w.rect.right() <= rect.x + 4.0
            && rect.x - w.rect.right() <= 36.0
            && !w.text.ends_with(':')
            && !w.text.ends_with('=')
    })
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
    KNOWN.iter().any(|&k| {
        clean == k
            || (clean.len() > k.len()
                && clean.ends_with(k)
                && clean.as_bytes()[clean.len() - k.len() - 1] == b' ')
    })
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
    if words.is_empty() || !words.iter().any(|w| w.text.trim_end().ends_with(':')) {
        return Vec::new();
    }

    // Group words into same-row segments split on horizontal gaps >= 20pt without allocating
    // per-segment Strings (only short <= 3-word colon candidates ever materialize a String).
    let mut sorted: Vec<&OcrWord> = words.iter().filter(|w| !w.text.trim().is_empty()).collect();
    sort_words_reading_order(&mut sorted, 5.5);

    struct Seg {
        rect: Rect,
        start_w: usize,
        end_w: usize,
        font_size: f32,
        ends_colon: bool,
        text_len: usize,
    }

    let mut segs: Vec<Seg> = Vec::with_capacity(sorted.len() / 2 + 1);
    for (wi, w) in sorted.iter().enumerate() {
        let fsz = w.font_size.unwrap_or(w.rect.h.max(9.0));
        let wt = w.text.trim();
        let w_ends_colon = wt.ends_with(':');
        if let Some(last) = segs.last_mut() {
            let same_row = (w.rect.center().y - last.rect.center().y).abs() <= 6.0;
            let gap = w.rect.x - last.rect.right();
            if same_row && gap >= -2.0 && gap <= fsz.max(9.0) * 1.65 {
                last.end_w = wi + 1;
                last.rect = last.rect.union(&w.rect);
                last.ends_colon = w_ends_colon;
                last.text_len += 1 + wt.len();
                continue;
            }
        }
        segs.push(Seg {
            rect: w.rect,
            start_w: wi,
            end_w: wi + 1,
            font_size: fsz,
            ends_colon: w_ends_colon,
            text_len: wt.len(),
        });
    }

    // Fast exit if no short segment ends with ':'
    if !segs
        .iter()
        .any(|s| s.ends_colon && (s.end_w - s.start_w) <= 3 && s.text_len >= 2 && s.text_len <= 30)
    {
        return Vec::new();
    }

    // Sort segment indices by rect.center().y for O(log S) same-row lookups
    let mut seg_by_cy: Vec<usize> = (0..segs.len()).collect();
    seg_by_cy.sort_by(|&a, &b| segs[a].rect.center().y.total_cmp(&segs[b].rect.center().y));

    let mut inferred = Vec::new();
    let mut label_buf = String::with_capacity(32);
    for (idx, seg) in segs.iter().enumerate() {
        let word_count = seg.end_w - seg.start_w;
        if !seg.ends_colon || seg.text_len < 2 || seg.text_len > 30 || word_count > 3 {
            continue;
        }
        // Skip numbered question headings like "1. Simplify:" or "2) Explain:"
        if sorted[seg.start_w]
            .text
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
        {
            continue;
        }
        label_buf.clear();
        for wi in seg.start_w..seg.end_w {
            if wi > seg.start_w {
                label_buf.push(' ');
            }
            label_buf.push_str(sorted[wi].text.trim());
        }
        let trimmed = label_buf.trim();
        if !trimmed.ends_with(':') || trimmed.len() < 2 || trimmed.len() > 30 {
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

        // Binary-search same-row segments within +/- 7pt of seg.rect.center().y
        let cy = seg.rect.center().y;
        let lo = seg_by_cy.partition_point(|&j| segs[j].rect.center().y < cy - 7.0);
        let mut next_same_row: Option<&Seg> = None;
        let mut multi_colon_row = false;
        for &j in &seg_by_cy[lo..] {
            let other = &segs[j];
            if other.rect.center().y > cy + 7.0 {
                break;
            }
            if j == idx {
                continue;
            }
            if other.rect.x > seg.rect.right() + 2.0 {
                if next_same_row.map_or(true, |cur| other.rect.x < cur.rect.x) {
                    next_same_row = Some(other);
                }
            }
            if !multi_colon_row && (other.end_w - other.start_w) <= 3 && other.ends_colon {
                multi_colon_row = true;
            }
        }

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

/// Prevents vertically stacked single-line answer rules from overlapping one another (O(F log F)).
fn resolve_stacked_line_overlaps(cands: &mut [FieldCandidate]) {
    let mut single_idxs: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| c.field.field_type == FieldType::SingleLineText)
        .map(|(i, _)| i)
        .collect();
    if single_idxs.len() < 2 {
        return;
    }
    single_idxs.sort_by(|&a, &b| {
        cands[a]
            .field
            .rect
            .bottom()
            .total_cmp(&cands[b].field.rect.bottom())
            .then_with(|| cands[a].field.rect.x.total_cmp(&cands[b].field.rect.x))
    });

    for pos in 1..single_idxs.len() {
        let i = single_idxs[pos];
        let ri = cands[i].field.rect;
        let mut min_top = ri.y;
        let mut prev = pos;
        while prev > 0 {
            prev -= 1;
            let j = single_idxs[prev];
            let rj = cands[j].field.rect;
            if rj.bottom() <= min_top {
                break;
            }
            if rj.bottom() <= ri.bottom() - 6.0
                && rj.x < ri.right() - 8.0
                && rj.right() > ri.x + 8.0
            {
                min_top = min_top.max(rj.bottom() + 1.0);
            }
        }
        if min_top > ri.y && ri.bottom() - min_top >= 10.0 {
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

fn is_duplicate_field(e: &FillableField, f: &FillableField) -> bool {
    if e.id == f.id {
        return true;
    }
    if !e.rect.intersects(&f.rect) {
        return false;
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
}

fn deduplicate_candidates(mut cands: Vec<FieldCandidate>) -> Vec<FillableField> {
    // Higher-priority candidates win when overlapping across types or sources
    cands.sort_by(|a, b| candidate_priority(b).cmp(&candidate_priority(a)));

    if cands.len() <= 32 {
        let mut out: Vec<FillableField> = Vec::with_capacity(cands.len());
        for c in cands {
            let f = c.field;
            if !out.iter().any(|e| is_duplicate_field(e, &f)) {
                out.push(f);
            }
        }
        return out;
    }

    // Spatial Y-strip index for O(F) deduplication on large forms/tables
    const STRIP_H: f32 = 32.0;
    let max_y = cands
        .iter()
        .map(|c| c.field.rect.bottom())
        .fold(0.0_f32, f32::max);
    let num_strips = ((max_y / STRIP_H).ceil() as usize + 1).clamp(1, 512);
    let mut strips: Vec<Vec<usize>> = vec![Vec::new(); num_strips];
    let mut out: Vec<FillableField> = Vec::with_capacity(cands.len());
    let mut seen_ids: std::collections::HashSet<crate::model::FieldId> =
        std::collections::HashSet::with_capacity(cands.len());
    let mut seen_stamp: Vec<u32> = Vec::with_capacity(cands.len());
    let mut stamp: u32 = 0;

    for c in cands {
        let f = c.field;
        if seen_ids.contains(&f.id) {
            continue;
        }
        let s0 = ((f.rect.y.max(0.0) / STRIP_H).floor() as usize).min(num_strips - 1);
        let s1 = ((f.rect.bottom().max(0.0) / STRIP_H).floor() as usize).min(num_strips - 1);
        stamp = stamp.wrapping_add(1);
        let mut dup = false;
        'outer: for s in s0..=s1 {
            for &oi in &strips[s] {
                if seen_stamp[oi] == stamp {
                    continue;
                }
                seen_stamp[oi] = stamp;
                if is_duplicate_field(&out[oi], &f) {
                    dup = true;
                    break 'outer;
                }
            }
        }
        if !dup {
            let oi = out.len();
            seen_ids.insert(f.id.clone());
            out.push(f);
            seen_stamp.push(0);
            for s in s0..=s1 {
                strips[s].push(oi);
            }
        }
    }
    out
}

/// Groups OCR words into text lines and attaches nearest label (left for lines, right/left for
/// checkboxes, header+row for table cells, left/above for boxes) and nearest preceding prompt.
fn attach_labels_and_prompts(fields: &mut [FillableField], words: &[OcrWord]) {
    if words.is_empty() || fields.is_empty() {
        return;
    }

    let mut sorted_words: Vec<&OcrWord> = words.iter().collect();
    sort_words_reading_order(&mut sorted_words, 6.0);

    struct TextLine {
        rect: Rect,
        text: String,
        font_hint: Option<FontHint>,
        is_prompt_like: bool,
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
            is_prompt_like: false,
        });
    }
    for l in &mut lines {
        let t = l.text.trim();
        l.is_prompt_like = t.ends_with(':')
            || t.ends_with('?')
            || t.chars().next().is_some_and(|c| c.is_ascii_digit())
            || t.len() >= 18;
    }

    // Sort lines strictly by rect.y (tie-break rect.x) for O(log L) partition_point window scans.
    lines.sort_by(|a, b| a.rect.y.total_cmp(&b.rect.y).then_with(|| a.rect.x.total_cmp(&b.rect.x)));
    let max_lh = lines.iter().map(|l| l.rect.h).fold(0.0_f32, f32::max);

    for field in fields.iter_mut() {
        let fc = field.rect.center();

        match field.field_type {
            FieldType::Checkbox => {
                // Right of checkbox on same row first; fall back to left of checkbox
                let lo = lines.partition_point(|l| l.rect.y < fc.y - 12.0 - max_lh * 0.5);
                let mut right_lbl: Option<&TextLine> = None;
                let mut left_lbl: Option<&TextLine> = None;
                for l in &lines[lo..] {
                    if l.rect.y > fc.y + 12.0 {
                        break;
                    }
                    if (l.rect.center().y - fc.y).abs() > 12.0 {
                        continue;
                    }
                    if l.rect.x >= field.rect.right() - 2.0
                        && l.rect.x - field.rect.right() <= 110.0
                    {
                        if right_lbl.map_or(true, |cur| {
                            (l.rect.x - field.rect.right()) < (cur.rect.x - field.rect.right())
                        }) {
                            right_lbl = Some(l);
                        }
                    } else if right_lbl.is_none()
                        && l.rect.right() <= field.rect.x + 2.0
                        && field.rect.x - l.rect.right() <= 100.0
                    {
                        if left_lbl.map_or(true, |cur| {
                            (field.rect.x - l.rect.right()) < (field.rect.x - cur.rect.right())
                        }) {
                            left_lbl = Some(l);
                        }
                    }
                }
                if let Some(l) = right_lbl.or(left_lbl) {
                    field.label = Some(l.text.clone());
                    field.font_hint = l.font_hint.clone();
                }
            }
            FieldType::TableCell => {
                // Scan backwards from lines ending above field.rect.y + 4.0 for nearest col header
                let hi = lines.partition_point(|l| l.rect.y <= field.rect.y + 4.0);
                let mut col_hdr: Option<&TextLine> = None;
                let mut best_col_dist = f32::INFINITY;
                for l in lines[..hi].iter().rev() {
                    if field.rect.y - (l.rect.y + max_lh) > best_col_dist {
                        break;
                    }
                    if l.rect.bottom() <= field.rect.y + 4.0
                        && l.rect.center().x >= field.rect.x - 8.0
                        && l.rect.center().x <= field.rect.right() + 8.0
                    {
                        let d = field.rect.y - l.rect.bottom();
                        if d < best_col_dist {
                            best_col_dist = d;
                            col_hdr = Some(l);
                        }
                    }
                }

                let row_lo = lines.partition_point(|l| l.rect.y < fc.y - 14.0 - max_lh * 0.5);
                let mut row_lbl: Option<&TextLine> = None;
                for l in &lines[row_lo..] {
                    if l.rect.y > fc.y + 14.0 {
                        break;
                    }
                    if (l.rect.center().y - fc.y).abs() <= 14.0
                        && l.rect.right() <= field.rect.x + 4.0
                    {
                        if row_lbl.map_or(true, |cur| {
                            (field.rect.x - l.rect.right()) < (field.rect.x - cur.rect.right())
                        }) {
                            row_lbl = Some(l);
                        }
                    }
                }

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
                let lo = lines.partition_point(|l| l.rect.y < fc.y - 14.0 - max_lh * 0.5);
                let mut left_lbl: Option<&TextLine> = None;
                for l in &lines[lo..] {
                    if l.rect.y > fc.y + 14.0 {
                        break;
                    }
                    if (l.rect.center().y - fc.y).abs() <= 14.0
                        && l.rect.right() <= field.rect.x + 6.0
                        && field.rect.x - l.rect.right() <= 160.0
                    {
                        if left_lbl.map_or(true, |cur| {
                            (field.rect.x - l.rect.right()) < (field.rect.x - cur.rect.right())
                        }) {
                            left_lbl = Some(l);
                        }
                    }
                }
                let picked = left_lbl.or_else(|| {
                    if matches!(
                        field.field_type,
                        FieldType::MultiLineText | FieldType::DrawingMathBox
                    ) {
                        let alo =
                            lines.partition_point(|l| l.rect.y < field.rect.y - 24.0 - max_lh);
                        let mut above_lbl: Option<&TextLine> = None;
                        for l in &lines[alo..] {
                            if l.rect.y > field.rect.y + 4.0 {
                                break;
                            }
                            if l.rect.bottom() <= field.rect.y + 4.0
                                && field.rect.y - l.rect.bottom() <= 24.0
                                && l.rect.x <= field.rect.right()
                                && l.rect.right() >= field.rect.x - 16.0
                            {
                                if above_lbl.map_or(true, |cur| {
                                    (field.rect.y - l.rect.bottom())
                                        < (field.rect.y - cur.rect.bottom())
                                }) {
                                    above_lbl = Some(l);
                                }
                            }
                        }
                        above_lbl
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

        // Nearest preceding prompt/question heading above the field via O(log L) Y-window
        let plo = lines.partition_point(|l| l.rect.y < field.rect.y - 140.0 - max_lh);
        let mut prompt: Option<&TextLine> = None;
        for l in &lines[plo..] {
            if l.rect.y > field.rect.y + 4.0 {
                break;
            }
            if l.is_prompt_like
                && l.rect.bottom() <= field.rect.y + 4.0
                && field.rect.y - l.rect.bottom() <= 140.0
            {
                if prompt.map_or(true, |cur| {
                    (field.rect.y - l.rect.bottom()) < (field.rect.y - cur.rect.bottom())
                }) {
                    prompt = Some(l);
                }
            }
        }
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
                                d.chars.len() < 8 || d.has_large_image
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
