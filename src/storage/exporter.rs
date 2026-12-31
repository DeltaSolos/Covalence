use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{BufWriter, Write as IoWrite};
use std::path::Path;

use lopdf::{dictionary, Document as PdfDoc, Object, ObjectId, Stream};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tiny_skia::Pixmap;

use crate::engine::{PdfEngine, PdfiumEngine};
use crate::model::{
    Document, FieldType, FillableField, FontFamilyHint, PageGuide, PageKind, PageState, Rect,
    Shape, ShapeKind, Stroke, StrokeStyle, StrokeTool,
};
use crate::render::math::draw_latex_field_rendered_styled;
use crate::render::text::{fit_font_size, measure_text_width, wrap_lines, FontAtlas};
use crate::render::{
    draw_rich_field_content, fit_wrapped_field_text, invert_ink_color_for_dark_theme,
    invert_pixmap_for_dark_theme, Theme,
};

/// Fixed-point Q16 unpremultiply table: `((c * UNPREMUL_Q16[a] + 32768) >> 16).min(255)`.
const UNPREMUL_Q16: [u32; 256] = {
    let mut lut = [0u32; 256];
    let mut a = 1usize;
    while a < 256 {
        lut[a] = ((255u32 << 16) + (a as u32 / 2)) / (a as u32);
        a += 1;
    }
    lut
};

struct HashingWriter<W: IoWrite> {
    inner: W,
    hasher: Sha256,
}

impl<W: IoWrite> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(mut self) -> std::io::Result<[u8; 32]> {
        self.inner.flush()?;
        let out = self.hasher.finalize();
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&out);
        Ok(arr)
    }
}

impl<W: IoWrite> IoWrite for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn add_compressed_content_stream(pdf: &mut PdfDoc, data: Vec<u8>) -> ObjectId {
    let mut stream = Stream::new(dictionary! {}, data);
    if stream.content.len() > 64 {
        let _ = stream.compress();
    }
    pdf.add_object(stream)
}

fn estimate_page_stream_cap(page: &PageState) -> usize {
    let stroke_pts: usize = page.strokes.iter().map(|s| s.points.len()).sum();
    (1024
        + stroke_pts * 14
        + page.ocr_words.len() * 48
        + page.fields.len() * 96
        + page.shapes.len() * 96)
        .min(512 * 1024)
}

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("refusing to overwrite externally modified PDF without force (:w!)")]
    ExternalEditBlocked,
    #[error("PDF error: {0}")]
    Pdf(#[from] lopdf::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid PDF structure: {0}")]
    Structure(String),
}

/// Full WYSIWYG export options matching the user's live view.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub force_overwrite: bool,
    pub pressure_gamma: f32,
    pub min_font_size_pt: f32,
    pub invert_dark: bool,
    pub dark_paper_bg: [u8; 4],
    pub dark_paper_fg: [u8; 4],
    pub force_default_font: bool,
    /// Optional ordered list of 0-based page indices to include (e.g. from `:export 1-5,8 out.pdf`).
    /// When `None`, exports all pages in `doc.pages`.
    pub page_range: Option<Vec<usize>>,
    /// When `true` (`--clean`), strips user fields, ink strokes, shapes, and placed images so a
    /// clean copy of the pages is exported.
    pub clean_copy: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        let dark = Theme::dark_default();
        Self {
            force_overwrite: false,
            pressure_gamma: 1.0,
            min_font_size_pt: 7.0,
            invert_dark: false,
            dark_paper_bg: dark.paper_dark_bg(),
            dark_paper_fg: dark.paper_dark_fg(),
            force_default_font: false,
            page_range: None,
            clean_copy: false,
        }
    }
}

/// Parses a 1-based page range specification like `"1-5,8"` or `"2,4-6"` into validated 0-based
/// page indices (preserving user-specified order, deduplicating nothing unless identical adjacent).
pub fn parse_export_page_range(spec: &str, total_pages: usize) -> Result<Vec<usize>, String> {
    if total_pages == 0 {
        return Err("document has no pages".to_string());
    }
    let mut out = Vec::new();
    for raw_part in spec.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a_s, b_s)) = part.split_once('-') {
            let a: usize = a_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number '{a_s}'"))?;
            let b: usize = b_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number '{b_s}'"))?;
            if a == 0 || b == 0 || a > total_pages || b > total_pages {
                return Err(format!(
                    "page range '{part}' out of bounds (1..={total_pages})"
                ));
            }
            if a <= b {
                for p in a..=b {
                    out.push(p - 1);
                }
            } else {
                for p in (b..=a).rev() {
                    out.push(p - 1);
                }
            }
        } else {
            let p: usize = part
                .parse()
                .map_err(|_| format!("invalid page number '{part}'"))?;
            if p == 0 || p > total_pages {
                return Err(format!("page {p} out of bounds (1..={total_pages})"));
            }
            out.push(p - 1);
        }
    }
    if out.is_empty() {
        return Err("empty page range".to_string());
    }
    Ok(out)
}

/// Rebuilds a standard, universally readable shareable PDF cleanly from `.covalence/<name>.orig.pdf`.
///
/// Guarantees (Spec §4 & §8 & §9):
/// - Per-page `MediaBox`/`CropBox` expanded seamlessly with exact on-screen margin guides (Grid/Dots/Ruled).
/// - Optional dark-invert WYSIWYG export when `opts.invert_dark` is enabled.
/// - LaTeX equations & rich/custom-font/Unicode fields rendered at crisp 300 DPI WYSIWYG with transparent
///   SMask + invisible searchable text layer so formatting never breaks on export.
/// - Plain text boxes use exact `FontAtlas` metrics & line wrapping so full text length exports cleanly.
/// - Unaccepted Proposed Fills and `shape.proposed == true` are STRICTLY EXCLUDED.
pub fn export_shareable_pdf(
    doc: &mut Document,
    dest_path: &Path,
    force_overwrite: bool,
    pressure_gamma: f32,
) -> Result<[u8; 32], ExportError> {
    export_shareable_pdf_with_options(doc, dest_path, force_overwrite, pressure_gamma, 7.0)
}

pub fn export_shareable_pdf_with_options(
    doc: &mut Document,
    dest_path: &Path,
    force_overwrite: bool,
    pressure_gamma: f32,
    min_font_size_pt: f32,
) -> Result<[u8; 32], ExportError> {
    let opts = ExportOptions {
        force_overwrite,
        pressure_gamma,
        min_font_size_pt,
        ..ExportOptions::default()
    };
    export_shareable_pdf_full(doc, dest_path, &opts, None)
}

pub fn export_shareable_pdf_full(
    doc: &mut Document,
    dest_path: &Path,
    opts: &ExportOptions,
    font_atlas_opt: Option<&FontAtlas>,
) -> Result<[u8; 32], ExportError> {
    if doc.external_edit_warning && !opts.force_overwrite && dest_path == doc.pdf_path {
        return Err(ExportError::ExternalEditBlocked);
    }

    let owned_atlas;
    let font_atlas: &FontAtlas = match font_atlas_opt {
        Some(a) => a,
        None => {
            owned_atlas = FontAtlas::new(None);
            &owned_atlas
        }
    };

    let mut dark_theme = Theme::dark_default();
    dark_theme.window_bg = opts.dark_paper_bg;
    dark_theme.fg = opts.dark_paper_fg;

    let dark_pdfium = if opts.invert_dark {
        PdfiumEngine::open(&doc.orig_backup_path).ok()
    } else {
        None
    };

    let mut pdf = PdfDoc::load(&doc.orig_backup_path)?;
    let orig_pages: BTreeMap<u32, ObjectId> = pdf.get_pages();
    let orig_page_ids: Vec<ObjectId> = orig_pages.values().copied().collect();

    // Locate root /Pages dictionary
    let catalog_id = pdf
        .trailer
        .get(b"Root")
        .and_then(|o| o.as_reference())
        .map_err(|e| ExportError::Structure(format!("missing Root: {e}")))?;
    let pages_root_id = pdf
        .get_dictionary(catalog_id)
        .and_then(|d| d.get(b"Pages"))
        .and_then(|o| o.as_reference())
        .map_err(|e| ExportError::Structure(format!("missing Pages: {e}")))?;

    // Shared standard Type1 fonts & translucent ExtGState for highlighters
    let font_sans_id = pdf.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let font_serif_id = pdf.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Times-Roman",
        "Encoding" => "WinAnsiEncoding",
    });
    let font_mono_id = pdf.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Courier",
        "Encoding" => "WinAnsiEncoding",
    });
    let gs_hl_id = if opts.invert_dark {
        pdf.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.36_f32,
            "CA" => 0.36_f32,
            "BM" => "Normal",
        })
    } else {
        pdf.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.35_f32,
            "CA" => 0.35_f32,
            "BM" => "Multiply",
        })
    };
    let gs_fill_id = pdf.add_object(dictionary! {
        "Type" => "ExtGState",
        "ca" => 0.25_f32,
        "CA" => 1.0_f32,
        "BM" => "Normal",
    });

    let page_indices: Vec<usize> = match &opts.page_range {
        Some(indices) => {
            if indices.is_empty() {
                return Err(ExportError::Structure("empty export page range".into()));
            }
            for &idx in indices {
                if idx >= doc.pages.len() {
                    return Err(ExportError::Structure(format!(
                        "export page index {} out of bounds (len {})",
                        idx,
                        doc.pages.len()
                    )));
                }
            }
            indices.clone()
        }
        None => (0..doc.pages.len()).collect(),
    };

    let mut new_kids: Vec<Object> = Vec::with_capacity(page_indices.len());

    let has_non_export_layers = doc.layers.iter().any(|l| !l.export);

    for &pidx in &page_indices {
        let raw_page = &doc.pages[pidx];
        let clean_page_owned;
        let page_state: &PageState = if opts.clean_copy {
            let mut cp = raw_page.clone();
            cp.fields.clear();
            cp.strokes.clear();
            cp.shapes.clear();
            cp.placed_images.clear();
            clean_page_owned = cp;
            &clean_page_owned
        } else if has_non_export_layers {
            let mut cp = raw_page.clone();
            cp.fields.retain(|f| doc.is_layer_exported(f.layer_id));
            cp.strokes.retain(|s| doc.is_layer_exported(s.layer_id));
            cp.shapes.retain(|sh| doc.is_layer_exported(sh.layer_id));
            cp.placed_images
                .retain(|im| doc.is_layer_exported(im.layer_id));
            clean_page_owned = cp;
            &clean_page_owned
        } else {
            raw_page
        };
        let page_id = match page_state.kind {
            PageKind::Original { orig_page_index } => {
                let id = *orig_page_ids.get(orig_page_index).ok_or_else(|| {
                    ExportError::Structure(format!(
                        "original page index {} not found in backup",
                        orig_page_index
                    ))
                })?;
                bake_original_page(
                    &mut pdf,
                    id,
                    orig_page_index,
                    pages_root_id,
                    page_state,
                    doc.guide_spacing_pt,
                    font_sans_id,
                    font_serif_id,
                    font_mono_id,
                    gs_hl_id,
                    gs_fill_id,
                    opts,
                    &dark_theme,
                    font_atlas,
                    dark_pdfium.as_ref(),
                )?;
                id
            }
            PageKind::BlankInserted { guide } => bake_blank_page(
                &mut pdf,
                pages_root_id,
                page_state,
                guide,
                doc.export_guides,
                doc.guide_spacing_pt,
                font_sans_id,
                font_serif_id,
                font_mono_id,
                gs_hl_id,
                gs_fill_id,
                opts,
                &dark_theme,
                font_atlas,
            )?,
        };
        new_kids.push(Object::Reference(page_id));
    }

    // Update root /Pages Kids and Count
    let total_pages = new_kids.len() as i64;
    if let Ok(pages_dict) = pdf.get_object_mut(pages_root_id).and_then(|o| o.as_dict_mut()) {
        pages_dict.set("Kids", Object::Array(new_kids));
        pages_dict.set("Count", Object::Integer(total_pages));
    }

    // Atomic save via temp file in same directory, hashing bytes in-flight (zero re-read!)
    let tmp_path = dest_path.with_extension("pdf.covtmp");
    let new_sha = {
        let file = fs::File::create(&tmp_path)?;
        let hashing = HashingWriter::new(file);
        let mut writer = BufWriter::with_capacity(64 * 1024, hashing);
        pdf.save_to(&mut writer)?;
        let hashing = writer.into_inner().map_err(|e| e.into_error())?;
        hashing.finish()?
    };
    fs::rename(&tmp_path, dest_path)?;

    if dest_path == doc.pdf_path {
        doc.last_export_sha256 = Some(new_sha);
        doc.external_edit_warning = false;
        doc.dirty = false;
    }
    Ok(new_sha)
}

struct OverflowNote {
    pdf_rect: [f32; 4],
    title: String,
    contents: String,
}

/// Smart light/white/gray ink inversion for exporting annotations drawn on dark GTK dynamic note
/// pages onto a default white PDF page:
/// - Pure white (`[255, 255, 255]`) and light grays (`sat <= 0.22 && luma >= 0.56`) invert cleanly
///   to crisp black / dark charcoal so handwriting & sketches drawn on a dark GTK canvas are
///   razor-sharp on white paper.
/// - Very pale tinted colors (`luma >= 0.78 && sat > 0.22`) darken proportionally while preserving
///   their hue.
/// - Saturated colors (red, blue, green, orange, purple) and already-dark colors stay untouched.
pub fn invert_light_ink_for_white_export(raw: [u8; 4]) -> [u8; 4] {
    let r = raw[0] as f32 / 255.0;
    let g = raw[1] as f32 / 255.0;
    let b = raw[2] as f32 / 255.0;
    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let sat = if max_c > 1e-4 {
        (max_c - min_c) / max_c
    } else {
        0.0
    };
    if sat <= 0.22 && luma >= 0.56 {
        // White / near-white / light gray -> crisp black / dark charcoal
        let inv_r = (255u8.saturating_sub(raw[0])).max(18);
        let inv_g = (255u8.saturating_sub(raw[1])).max(18);
        let inv_b = (255u8.saturating_sub(raw[2])).max(22);
        [inv_r, inv_g, inv_b, raw[3]]
    } else if luma >= 0.78 {
        // Very pale tint (e.g. chalky cyan/yellow/pink on dark theme) -> darken preserving hue
        let scale = (0.42 / luma).clamp(0.25, 0.75);
        [
            (raw[0] as f32 * scale).round().clamp(16.0, 220.0) as u8,
            (raw[1] as f32 * scale).round().clamp(16.0, 220.0) as u8,
            (raw[2] as f32 * scale).round().clamp(16.0, 220.0) as u8,
            raw[3],
        ]
    } else {
        raw
    }
}

#[inline]
fn resolve_export_color_for_page(
    raw: [u8; 4],
    page: &PageState,
    opts: &ExportOptions,
    dark_theme: &Theme,
) -> [u8; 4] {
    if opts.invert_dark {
        if page.is_dynamic_note {
            raw
        } else {
            invert_ink_color_for_dark_theme(raw, dark_theme)
        }
    } else if page.is_dynamic_note {
        invert_light_ink_for_white_export(raw)
    } else {
        raw
    }
}

#[inline]
#[allow(dead_code)]
fn resolve_export_color(raw: [u8; 4], opts: &ExportOptions, dark_theme: &Theme) -> [u8; 4] {
    if opts.invert_dark {
        invert_ink_color_for_dark_theme(raw, dark_theme)
    } else {
        raw
    }
}

#[allow(clippy::too_many_arguments)]
fn bake_original_page(
    pdf: &mut PdfDoc,
    page_id: ObjectId,
    orig_page_index: usize,
    pages_root_id: ObjectId,
    page: &PageState,
    guide_spacing_pt: f32,
    font_sans_id: ObjectId,
    font_serif_id: ObjectId,
    font_mono_id: ObjectId,
    gs_hl_id: ObjectId,
    gs_fill_id: ObjectId,
    opts: &ExportOptions,
    dark_theme: &Theme,
    font_atlas: &FontAtlas,
    dark_pdfium: Option<&PdfiumEngine>,
) -> Result<(), ExportError> {
    let total_w = page.total_width();
    let total_h = page.total_height();
    let m = page.margins;
    let c = page.crop;
    let vis_w = page.visible_pdf_width();
    let vis_h = page.visible_pdf_height();

    let existing_contents = collect_content_refs(pdf, page_id);
    let mut xobj_entries: Vec<(String, ObjectId)> = Vec::new();

    // 1. Pre-stream: solid seamless paper background + expanded-margin guide (ALWAYS exported when chosen!)
    let (bg_r, bg_g, bg_b) = if opts.invert_dark {
        rgb_f32(opts.dark_paper_bg)
    } else {
        (1.0, 1.0, 1.0)
    };
    let has_expanded_margin = page.margin_guide != PageGuide::Blank
        && (m.top > 0.5 || m.right > 0.5 || m.bottom > 0.5 || m.left > 0.5);
    let mut pre = String::with_capacity(if has_expanded_margin { 8192 } else { 256 });
    let _ = writeln!(
        pre,
        "q {:.3} {:.3} {:.3} rg 0 0 {:.3} {:.3} re f Q",
        bg_r, bg_g, bg_b, total_w, total_h
    );

    if has_expanded_margin {
        write_page_guide(
            &mut pre,
            page.margin_guide,
            total_w,
            total_h,
            guide_spacing_pt,
            opts.invert_dark,
            Some((m.left, m.bottom, m.left + vis_w, m.bottom + vis_h)),
        );
        // Mask the visible cropped PDF page area back to solid paper bg so the guide only shows in expanded margins
        let _ = writeln!(
            pre,
            "q {:.3} {:.3} {:.3} rg {:.3} {:.3} {:.3} {:.3} re f Q",
            bg_r, bg_g, bg_b, m.left, m.bottom, vis_w, vis_h
        );
    }

    // If exporting with dark invert, render the original PDF page at 216 DPI and apply the exact
    // on-screen dark inversion transform (strictly cropped to `page.crop`) so export matches 1:1.
    let mut dark_orig_embedded = false;
    if opts.invert_dark {
        if let Some(engine) = dark_pdfium {
            if let Ok(img) = engine.render_page(orig_page_index, 216.0) {
                if let Some(size) = tiny_skia::IntSize::from_wh(img.width, img.height) {
                    if let Some(mut pm) = Pixmap::from_vec(img.rgba, size) {
                        invert_pixmap_for_dark_theme(&mut pm, opts.dark_paper_bg, opts.dark_paper_fg);
                        let embed_pm = if let Some([u0, v0, u1, v1]) = page.crop_uv() {
                            let iw = pm.width();
                            let ih = pm.height();
                            let px0 = ((u0 * iw as f32).floor() as u32).min(iw.saturating_sub(1));
                            let py0 = ((v0 * ih as f32).floor() as u32).min(ih.saturating_sub(1));
                            let px1 = ((u1 * iw as f32).ceil() as u32).clamp(px0 + 1, iw);
                            let py1 = ((v1 * ih as f32).ceil() as u32).clamp(py0 + 1, ih);
                            let cw = px1 - px0;
                            let ch = py1 - py0;
                            if let Some(mut cropped) = Pixmap::new(cw, ch) {
                                let src_data = pm.data();
                                let dst_data = cropped.data_mut();
                                let src_stride = iw as usize * 4;
                                let dst_stride = cw as usize * 4;
                                for row in 0..ch as usize {
                                    let s_off = (py0 as usize + row) * src_stride + px0 as usize * 4;
                                    let d_off = row * dst_stride;
                                    dst_data[d_off..d_off + dst_stride]
                                        .copy_from_slice(&src_data[s_off..s_off + dst_stride]);
                                }
                                cropped
                            } else {
                                pm
                            }
                        } else {
                            pm
                        };
                        let xobj_id = add_rgb_pixmap_xobject_owned(pdf, embed_pm, opts.dark_paper_bg);
                        let name = "CovDarkOrig".to_string();
                        let _ = writeln!(
                            pre,
                            "q {:.3} 0 0 {:.3} {:.3} {:.3} cm /{} Do Q",
                            vis_w, vis_h, m.left, m.bottom, name
                        );
                        xobj_entries.push((name, xobj_id));
                        dark_orig_embedded = true;
                    }
                }
            }
        }
    }

    if !dark_orig_embedded {
        // Highlighters drawn BEFORE original content (under text) using translucent multiply
        write_highlighters(&mut pre, page, opts, dark_theme);
        // Clip strictly to the visible cropped PDF rect (`W n`) and shift original content stream
        // by `(m.left - c.left, m.bottom - c.bottom)` so cropped pixels NEVER bleed into margins!
        if !c.is_zero() {
            let _ = writeln!(
                pre,
                "q {:.3} {:.3} {:.3} {:.3} re W n 1 0 0 1 {:.3} {:.3} cm",
                m.left,
                m.bottom,
                vis_w,
                vis_h,
                m.left - c.left,
                m.bottom - c.bottom
            );
        } else {
            let _ = writeln!(pre, "q 1 0 0 1 {:.3} {:.3} cm", m.left, m.bottom);
        }
    }

    // 2. Post-stream: close transform + placed snip images + highlighters (dark) + fields + strokes + shapes
    let mut post = String::with_capacity(estimate_page_stream_cap(page));
    if !dark_orig_embedded {
        let _ = writeln!(post, "Q");
    }
    let mut extra_gs_entries: Vec<(String, ObjectId)> = Vec::new();
    write_placed_images_into_stream(
        pdf,
        page,
        opts,
        &mut post,
        &mut xobj_entries,
        &mut extra_gs_entries,
    );
    if dark_orig_embedded {
        write_highlighters(&mut post, page, opts, dark_theme);
    }
    write_invisible_ocr(&mut post, page);
    let overflow_notes = write_accepted_fields(
        pdf,
        &mut post,
        page,
        opts,
        dark_theme,
        font_atlas,
        &mut xobj_entries,
    );
    write_pen_strokes(&mut post, page, opts, dark_theme);
    write_accepted_shapes(&mut post, page, opts, dark_theme);

    let pre_id = add_compressed_content_stream(pdf, pre.into_bytes());
    let post_id = add_compressed_content_stream(pdf, post.into_bytes());

    let mut content_arr = Vec::with_capacity(existing_contents.len() + 2);
    content_arr.push(Object::Reference(pre_id));
    if !dark_orig_embedded {
        for cid in existing_contents {
            content_arr.push(Object::Reference(cid));
        }
    }
    content_arr.push(Object::Reference(post_id));

    ensure_page_resources(
        pdf,
        page_id,
        font_sans_id,
        font_serif_id,
        font_mono_id,
        gs_hl_id,
        gs_fill_id,
        &xobj_entries,
        &extra_gs_entries,
    )?;

    // Append clickable PDF Text annotations over `...` badges for any overflowed fields
    let new_annot_ids = create_overflow_note_annots(pdf, &overflow_notes);
    let mut existing_annots = collect_annot_refs(pdf, page_id);
    existing_annots.extend(new_annot_ids);

    let page_dict = pdf.get_object_mut(page_id)?.as_dict_mut()?;
    page_dict.set("Parent", Object::Reference(pages_root_id));
    let box_arr = Object::Array(vec![
        Object::Real(0.0),
        Object::Real(0.0),
        Object::Real(total_w),
        Object::Real(total_h),
    ]);
    page_dict.set("MediaBox", box_arr.clone());
    page_dict.set("CropBox", box_arr);
    if page.rotation_deg != 0 {
        page_dict.set("Rotate", Object::Integer((page.rotation_deg % 360) as i64));
    }
    page_dict.set("Contents", Object::Array(content_arr));
    if !existing_annots.is_empty() {
        page_dict.set(
            "Annots",
            Object::Array(existing_annots.into_iter().map(Object::Reference).collect()),
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn bake_blank_page(
    pdf: &mut PdfDoc,
    pages_root_id: ObjectId,
    page: &PageState,
    guide: PageGuide,
    export_guides: bool,
    guide_spacing_pt: f32,
    font_sans_id: ObjectId,
    font_serif_id: ObjectId,
    font_mono_id: ObjectId,
    gs_hl_id: ObjectId,
    gs_fill_id: ObjectId,
    opts: &ExportOptions,
    dark_theme: &Theme,
    font_atlas: &FontAtlas,
) -> Result<ObjectId, ExportError> {
    let total_w = page.total_width();
    let total_h = page.total_height();
    let mut xobj_entries: Vec<(String, ObjectId)> = Vec::new();

    let (bg_r, bg_g, bg_b) = if opts.invert_dark {
        rgb_f32(opts.dark_paper_bg)
    } else {
        (1.0, 1.0, 1.0)
    };
    let mut stream_str = String::with_capacity(estimate_page_stream_cap(page) + 2048);
    let _ = writeln!(
        stream_str,
        "q {:.3} {:.3} {:.3} rg 0 0 {:.3} {:.3} re f Q",
        bg_r, bg_g, bg_b, total_w, total_h
    );
    let effective_guide = if page.margin_guide != PageGuide::Blank {
        page.margin_guide
    } else {
        guide
    };
    if export_guides || page.margin_guide != PageGuide::Blank {
        write_page_guide(
            &mut stream_str,
            effective_guide,
            total_w,
            total_h,
            guide_spacing_pt,
            opts.invert_dark,
            None,
        );
    }
    let mut extra_gs_entries: Vec<(String, ObjectId)> = Vec::new();
    write_placed_images_into_stream(
        pdf,
        page,
        opts,
        &mut stream_str,
        &mut xobj_entries,
        &mut extra_gs_entries,
    );
    write_highlighters(&mut stream_str, page, opts, dark_theme);
    let overflow_notes = write_accepted_fields(
        pdf,
        &mut stream_str,
        page,
        opts,
        dark_theme,
        font_atlas,
        &mut xobj_entries,
    );
    write_pen_strokes(&mut stream_str, page, opts, dark_theme);
    write_accepted_shapes(&mut stream_str, page, opts, dark_theme);

    let annot_ids = create_overflow_note_annots(pdf, &overflow_notes);
    let content_id = add_compressed_content_stream(pdf, stream_str.into_bytes());
    let box_arr = Object::Array(vec![
        Object::Real(0.0),
        Object::Real(0.0),
        Object::Real(total_w),
        Object::Real(total_h),
    ]);
    let mut gs_dict = dictionary! {
        "CovHL" => Object::Reference(gs_hl_id),
        "CovFillGS" => Object::Reference(gs_fill_id),
    };
    for (name, id) in extra_gs_entries {
        gs_dict.set(name.as_bytes(), Object::Reference(id));
    }
    let mut res_dict = dictionary! {
        "Font" => dictionary! {
            "CovSans" => Object::Reference(font_sans_id),
            "CovSerif" => Object::Reference(font_serif_id),
            "CovMono" => Object::Reference(font_mono_id),
        },
        "ExtGState" => Object::Dictionary(gs_dict),
    };
    if !xobj_entries.is_empty() {
        let mut xdict = lopdf::Dictionary::new();
        for (name, id) in xobj_entries {
            xdict.set(name.as_bytes(), Object::Reference(id));
        }
        res_dict.set("XObject", Object::Dictionary(xdict));
    }
    let mut dict = dictionary! {
        "Type" => "Page",
        "Parent" => Object::Reference(pages_root_id),
        "MediaBox" => box_arr.clone(),
        "CropBox" => box_arr,
        "Resources" => res_dict,
        "Contents" => Object::Reference(content_id),
    };
    if !annot_ids.is_empty() {
        dict.set(
            "Annots",
            Object::Array(annot_ids.into_iter().map(Object::Reference).collect()),
        );
    }
    if page.rotation_deg != 0 {
        dict.set("Rotate", Object::Integer((page.rotation_deg % 360) as i64));
    }
    let page_id = pdf.add_object(dict);
    Ok(page_id)
}

fn collect_annot_refs(pdf: &PdfDoc, page_id: ObjectId) -> Vec<ObjectId> {
    let Ok(dict) = pdf.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(annots) = dict.get(b"Annots") else {
        return Vec::new();
    };
    match annots {
        Object::Array(arr) => arr.iter().filter_map(|o| o.as_reference().ok()).collect(),
        Object::Reference(id) => pdf
            .get_object(*id)
            .ok()
            .and_then(|o| o.as_array().ok())
            .map(|arr| arr.iter().filter_map(|o| o.as_reference().ok()).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Creates standard PDF `/Subtype /Text` sticky-note annotations anchored directly over the `...`
/// overflow badges so clicking `...` in any PDF viewer opens the complete untruncated field text.
fn create_overflow_note_annots(pdf: &mut PdfDoc, notes: &[OverflowNote]) -> Vec<ObjectId> {
    let mut ids = Vec::with_capacity(notes.len());
    for note in notes {
        let w = (note.pdf_rect[2] - note.pdf_rect[0]).max(12.0);
        let h = (note.pdf_rect[3] - note.pdf_rect[1]).max(8.0);
        let ap_stream = format!(
            "q 0.22 0.42 0.78 rg 0 0 {w:.2} {h:.2} re f \
             1 1 1 rg {:.2} {:.2} 1.6 1.6 re f {:.2} {:.2} 1.6 1.6 re f {:.2} {:.2} 1.6 1.6 re f Q\n",
            w * 0.24 - 0.8,
            h * 0.5 - 0.8,
            w * 0.50 - 0.8,
            h * 0.5 - 0.8,
            w * 0.76 - 0.8,
            h * 0.5 - 0.8,
        );
        let ap_id = pdf.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => Object::Array(vec![
                    Object::Real(0.0),
                    Object::Real(0.0),
                    Object::Real(w),
                    Object::Real(h),
                ]),
            },
            ap_stream.into_bytes(),
        ));
        let annot_id = pdf.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => Object::Array(vec![
                Object::Real(note.pdf_rect[0]),
                Object::Real(note.pdf_rect[1]),
                Object::Real(note.pdf_rect[2]),
                Object::Real(note.pdf_rect[3]),
            ]),
            "T" => Object::string_literal(note.title.as_str()),
            "Contents" => Object::string_literal(note.contents.as_str()),
            "Name" => "Comment",
            "C" => Object::Array(vec![
                Object::Real(0.22),
                Object::Real(0.42),
                Object::Real(0.78),
            ]),
            "F" => Object::Integer(4), // Print flag
            "Open" => Object::Boolean(false),
            "AP" => dictionary! {
                "N" => Object::Reference(ap_id),
            },
        });
        ids.push(annot_id);
    }
    ids
}

fn collect_content_refs(pdf: &PdfDoc, page_id: ObjectId) -> Vec<ObjectId> {
    let Ok(dict) = pdf.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(contents) = dict.get(b"Contents") else {
        return Vec::new();
    };
    match contents {
        Object::Reference(id) => vec![*id],
        Object::Array(arr) => arr.iter().filter_map(|o| o.as_reference().ok()).collect(),
        _ => Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_page_resources(
    pdf: &mut PdfDoc,
    page_id: ObjectId,
    font_sans_id: ObjectId,
    font_serif_id: ObjectId,
    font_mono_id: ObjectId,
    gs_hl_id: ObjectId,
    gs_fill_id: ObjectId,
    xobj_entries: &[(String, ObjectId)],
    extra_gs_entries: &[(String, ObjectId)],
) -> Result<(), ExportError> {
    let res_ref = pdf
        .get_dictionary(page_id)
        .ok()
        .and_then(|d| d.get(b"Resources").ok())
        .and_then(|o| o.as_reference().ok());

    let mut res_dict = if let Some(rid) = res_ref {
        pdf.get_dictionary(rid)?.clone()
    } else if let Ok(d) = pdf
        .get_dictionary(page_id)
        .and_then(|d| d.get(b"Resources"))
        .and_then(|o| o.as_dict())
    {
        d.clone()
    } else {
        lopdf::Dictionary::new()
    };

    // Merge /Font
    let mut font_dict = match res_dict.get(b"Font") {
        Ok(Object::Reference(fid)) => pdf.get_dictionary(*fid).cloned().unwrap_or_default(),
        Ok(Object::Dictionary(d)) => d.clone(),
        _ => lopdf::Dictionary::new(),
    };
    font_dict.set("CovSans", Object::Reference(font_sans_id));
    font_dict.set("CovSerif", Object::Reference(font_serif_id));
    font_dict.set("CovMono", Object::Reference(font_mono_id));
    res_dict.set("Font", Object::Dictionary(font_dict));

    // Merge /ExtGState
    let mut gs_dict = match res_dict.get(b"ExtGState") {
        Ok(Object::Reference(gid)) => pdf.get_dictionary(*gid).cloned().unwrap_or_default(),
        Ok(Object::Dictionary(d)) => d.clone(),
        _ => lopdf::Dictionary::new(),
    };
    gs_dict.set("CovHL", Object::Reference(gs_hl_id));
    gs_dict.set("CovFillGS", Object::Reference(gs_fill_id));
    for (name, id) in extra_gs_entries {
        gs_dict.set(name.as_bytes(), Object::Reference(*id));
    }
    res_dict.set("ExtGState", Object::Dictionary(gs_dict));

    // Merge /XObject
    if !xobj_entries.is_empty() {
        let mut xdict = match res_dict.get(b"XObject") {
            Ok(Object::Reference(xid)) => pdf.get_dictionary(*xid).cloned().unwrap_or_default(),
            Ok(Object::Dictionary(d)) => d.clone(),
            _ => lopdf::Dictionary::new(),
        };
        for (name, id) in xobj_entries {
            xdict.set(name.as_bytes(), Object::Reference(*id));
        }
        res_dict.set("XObject", Object::Dictionary(xdict));
    }

    let page_dict = pdf.get_object_mut(page_id)?.as_dict_mut()?;
    page_dict.set("Resources", Object::Dictionary(res_dict));
    Ok(())
}

/// Converts top-down page coordinates `(x, y)` (relative to original page top-left)
/// to bottom-up PDF coordinates inside the cropped + expanded MediaBox `[0, 0, total_w, total_h]`.
#[inline]
fn to_pdf_xy(page: &PageState, x: f32, y: f32) -> (f32, f32) {
    let px = (x - page.crop.left) + page.margins.left;
    let py = page.total_height() - ((y - page.crop.top) + page.margins.top);
    (px, py)
}

pub(crate) fn write_page_guide(
    out: &mut String,
    guide: PageGuide,
    total_w: f32,
    total_h: f32,
    spacing_pt: f32,
    invert_dark: bool,
    mask_rect: Option<(f32, f32, f32, f32)>,
) {
    let step = spacing_pt.clamp(8.0, 48.0);
    match guide {
        PageGuide::Blank => {}
        PageGuide::DotGrid => {
            if invert_dark {
                out.push_str("q 0.34 0.36 0.42 rg\n");
            } else {
                out.push_str("q 0.72 0.76 0.82 rg\n");
            }
            let mut y_td = step;
            while y_td < total_h - 4.0 {
                let py = total_h - y_td;
                let y_in_mask = mask_rect.is_some_and(|(_, my0, _, my1)| {
                    py - 0.7 >= my0 + 0.5 && py + 0.7 <= my1 - 0.5
                });
                let mut x = step;
                let mut row_has_dot = false;
                while x < total_w - 4.0 {
                    if y_in_mask {
                        if let Some((mx0, _, mx1, _)) = mask_rect {
                            if x - 0.7 >= mx0 + 0.5 && x + 0.7 <= mx1 - 0.5 {
                                x += step;
                                continue;
                            }
                        }
                    }
                    let _ = write!(out, "{:.2} {:.2} 1.4 1.4 re ", x - 0.7, py - 0.7);
                    row_has_dot = true;
                    x += step;
                }
                if row_has_dot {
                    out.push_str("f\n");
                }
                y_td += step;
            }
            out.push_str("Q\n");
        }
        PageGuide::Ruled => {
            if invert_dark {
                out.push_str("q 0.31 0.34 0.40 RG 0.6 w\n");
            } else {
                out.push_str("q 0.78 0.83 0.90 RG 0.6 w\n");
            }
            let right_x = total_w - 16.0;
            let mut y_td = step;
            let mut any = false;
            while y_td < total_h - 8.0 {
                let py = total_h - y_td;
                let _ = writeln!(out, "16 {:.2} m {:.2} {:.2} l", py, right_x, py);
                any = true;
                y_td += step;
            }
            if any {
                out.push_str("S\n");
            }
            out.push_str("Q\n");
        }
        PageGuide::Graph => {
            let (min_r, min_g, min_b) = if invert_dark {
                (0.24, 0.26, 0.31)
            } else {
                (0.84, 0.88, 0.93)
            };
            let (maj_r, maj_g, maj_b) = if invert_dark {
                (0.35, 0.38, 0.45)
            } else {
                (0.71, 0.76, 0.84)
            };
            out.push_str("q\n");

            // Batch 1: all minor lines under one RG/w + single S
            let _ = writeln!(out, "{:.3} {:.3} {:.3} RG 0.4 w", min_r, min_g, min_b);
            let mut has_minor = false;
            let mut xi = 1usize;
            while (xi as f32) * step < total_w {
                if xi % 5 != 0 {
                    let x = xi as f32 * step;
                    let _ = writeln!(out, "{:.2} 0 m {:.2} {:.2} l", x, x, total_h);
                    has_minor = true;
                }
                xi += 1;
            }
            let mut yi = 1usize;
            while (yi as f32) * step < total_h {
                if yi % 5 != 0 {
                    let py = total_h - yi as f32 * step;
                    let _ = writeln!(out, "0 {:.2} m {:.2} {:.2} l", py, total_w, py);
                    has_minor = true;
                }
                yi += 1;
            }
            if has_minor {
                out.push_str("S\n");
            }

            // Batch 2: all major lines under one RG/w + single S
            let _ = writeln!(out, "{:.3} {:.3} {:.3} RG 0.65 w", maj_r, maj_g, maj_b);
            let mut has_major = false;
            let mut xi = 5usize;
            while (xi as f32) * step < total_w {
                let x = xi as f32 * step;
                let _ = writeln!(out, "{:.2} 0 m {:.2} {:.2} l", x, x, total_h);
                has_major = true;
                xi += 5;
            }
            let mut yi = 5usize;
            while (yi as f32) * step < total_h {
                let py = total_h - yi as f32 * step;
                let _ = writeln!(out, "0 {:.2} m {:.2} {:.2} l", py, total_w, py);
                has_major = true;
                yi += 5;
            }
            if has_major {
                out.push_str("S\n");
            }

            out.push_str("Q\n");
        }
        PageGuide::Cornell => {
            let header_h = (total_h * 0.095).clamp(48.0, 84.0);
            let summary_h = (total_h * 0.16).clamp(64.0, 148.0);
            let cue_x = (total_w * 0.28).clamp(80.0, 220.0);
            let pad_x = 18.0_f32;
            let header_py = total_h - header_h;
            let summary_py = summary_h;

            out.push_str("q\n");
            // Horizontal ruled lines in notes area (right of cue column, between header & summary)
            let (rl_r, rl_g, rl_b) = if invert_dark {
                (0.28, 0.31, 0.37)
            } else {
                (0.80, 0.85, 0.91)
            };
            let _ = writeln!(out, "{rl_r:.3} {rl_g:.3} {rl_b:.3} RG 0.55 w");
            let mut y_td = header_h + step;
            let mut has_lines = false;
            while y_td < total_h - summary_h - 4.0 {
                let py = total_h - y_td;
                let _ = writeln!(
                    out,
                    "{:.2} {:.2} m {:.2} {:.2} l",
                    cue_x + 8.0,
                    py,
                    (total_w - pad_x).max(cue_x + 12.0),
                    py
                );
                has_lines = true;
                y_td += step;
            }
            if has_lines {
                out.push_str("S\n");
            }

            // Crisp Cornell structural dividers: header bar, cue column rule, bottom summary bar
            let (div_r, div_g, div_b) = if invert_dark {
                (0.45, 0.50, 0.60)
            } else {
                (0.56, 0.64, 0.76)
            };
            let _ = writeln!(out, "{div_r:.3} {div_g:.3} {div_b:.3} RG 1.0 w");
            let _ = writeln!(
                out,
                "{pad_x:.2} {header_py:.2} m {:.2} {header_py:.2} l",
                (total_w - pad_x).max(pad_x + 10.0)
            );
            let _ = writeln!(
                out,
                "{pad_x:.2} {summary_py:.2} m {:.2} {summary_py:.2} l",
                (total_w - pad_x).max(pad_x + 10.0)
            );
            let _ = writeln!(out, "{cue_x:.2} {summary_py:.2} m {cue_x:.2} {header_py:.2} l S");
            out.push_str("Q\n");
        }
        PageGuide::HexGrid => {
            // Organic-chemistry pointy-top hexagonal lattice
            let r = (step * 0.78).clamp(8.0, 32.0);
            let hex_w = r * 3.0_f32.sqrt();
            let row_dy = r * 1.5;
            let (hr, hg, hb) = if invert_dark {
                (0.32, 0.35, 0.42)
            } else {
                (0.75, 0.80, 0.87)
            };
            out.push_str("q\n");
            let _ = writeln!(out, "{hr:.3} {hg:.3} {hb:.3} RG 0.5 w");
            let rows = ((total_h / row_dy).ceil() as isize) + 2;
            let cols = ((total_w / hex_w).ceil() as isize) + 2;
            let mut any = false;
            for row in -1..=rows {
                let cy_td = row as f32 * row_dy;
                let x_off = if row.rem_euclid(2) == 1 {
                    hex_w * 0.5
                } else {
                    0.0
                };
                for col in -1..=cols {
                    let cx = col as f32 * hex_w + x_off;
                    // Draw 3 unique edges per cell (top-left, top-right, right) to avoid double-stroking!
                    let v0 = (cx, total_h - (cy_td - r)); // top
                    let v1 = (cx + hex_w * 0.5, total_h - (cy_td - r * 0.5)); // upper-right
                    let v2 = (cx + hex_w * 0.5, total_h - (cy_td + r * 0.5)); // lower-right
                    let v5 = (cx - hex_w * 0.5, total_h - (cy_td - r * 0.5)); // upper-left
                    if cx + hex_w < 0.0 || cx - hex_w > total_w || cy_td + r < 0.0 || cy_td - r > total_h
                    {
                        continue;
                    }
                    let _ = writeln!(
                        out,
                        "{:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l {:.2} {:.2} l",
                        v5.0, v5.1, v0.0, v0.1, v1.0, v1.1, v2.0, v2.1
                    );
                    any = true;
                }
            }
            if any {
                out.push_str("S\n");
            }
            out.push_str("Q\n");
        }
        PageGuide::Isometric => {
            // Crisp 30° / 150° / 90° isometric drafting grid clipped cleanly to page rect
            let dx = (step * 0.866_025_4).clamp(7.0, 42.0);
            let dy = (dx / 3.0_f32.sqrt()).max(4.0);
            let slope = 1.0_f32 / 3.0_f32.sqrt(); // tan(30°)
            let (ir, ig, ib) = if invert_dark {
                (0.30, 0.33, 0.40)
            } else {
                (0.77, 0.82, 0.89)
            };
            out.push_str("q\n");
            let _ = writeln!(out, "0 0 {:.2} {:.2} re W n", total_w, total_h);
            let _ = writeln!(out, "{ir:.3} {ig:.3} {ib:.3} RG 0.45 w");
            let mut any = false;
            // Vertical lines
            let mut x = dx;
            while x < total_w {
                let _ = writeln!(out, "{x:.2} 0 m {x:.2} {total_h:.2} l");
                any = true;
                x += dx;
            }
            // +30° lines (y = c + slope * x)
            let span_y = total_w * slope;
            let mut c = -span_y;
            let step_y = dy * 2.0;
            while c < total_h + span_y {
                let y0 = c;
                let y1 = c + span_y;
                let _ = writeln!(out, "0 {y0:.2} m {total_w:.2} {y1:.2} l");
                any = true;
                c += step_y;
            }
            // -30° lines (y = c - slope * x)
            let mut c2 = 0.0_f32;
            while c2 < total_h + span_y {
                let y0 = c2;
                let y1 = c2 - span_y;
                let _ = writeln!(out, "0 {y0:.2} m {total_w:.2} {y1:.2} l");
                any = true;
                c2 += step_y;
            }
            if any {
                out.push_str("S\n");
            }
            out.push_str("Q\n");
        }
        PageGuide::Millimeter => {
            // Engineering millimeter paper: 1mm fine, 5mm medium, 10mm major
            let mm = crate::model::PT_PER_MM;
            let (f_r, f_g, f_b) = if invert_dark {
                (0.20, 0.23, 0.26)
            } else {
                (0.88, 0.92, 0.90)
            };
            let (m_r, m_g, m_b) = if invert_dark {
                (0.27, 0.31, 0.34)
            } else {
                (0.77, 0.85, 0.81)
            };
            let (b_r, b_g, b_b) = if invert_dark {
                (0.36, 0.42, 0.45)
            } else {
                (0.62, 0.74, 0.68)
            };
            out.push_str("q\n");
            // 1mm fine lines
            let _ = writeln!(out, "{f_r:.3} {f_g:.3} {f_b:.3} RG 0.22 w");
            let mut any = false;
            let mut xi = 1usize;
            while (xi as f32) * mm < total_w {
                if xi % 5 != 0 {
                    let x = xi as f32 * mm;
                    let _ = writeln!(out, "{x:.2} 0 m {x:.2} {total_h:.2} l");
                    any = true;
                }
                xi += 1;
            }
            let mut yi = 1usize;
            while (yi as f32) * mm < total_h {
                if yi % 5 != 0 {
                    let py = total_h - yi as f32 * mm;
                    let _ = writeln!(out, "0 {py:.2} m {total_w:.2} {py:.2} l");
                    any = true;
                }
                yi += 1;
            }
            if any {
                out.push_str("S\n");
            }
            // 5mm medium lines
            let _ = writeln!(out, "{m_r:.3} {m_g:.3} {m_b:.3} RG 0.42 w");
            let mut any5 = false;
            let mut xi = 5usize;
            while (xi as f32) * mm < total_w {
                if xi % 10 != 0 {
                    let x = xi as f32 * mm;
                    let _ = writeln!(out, "{x:.2} 0 m {x:.2} {total_h:.2} l");
                    any5 = true;
                }
                xi += 5;
            }
            let mut yi = 5usize;
            while (yi as f32) * mm < total_h {
                if yi % 10 != 0 {
                    let py = total_h - yi as f32 * mm;
                    let _ = writeln!(out, "0 {py:.2} m {total_w:.2} {py:.2} l");
                    any5 = true;
                }
                yi += 5;
            }
            if any5 {
                out.push_str("S\n");
            }
            // 10mm major lines
            let _ = writeln!(out, "{b_r:.3} {b_g:.3} {b_b:.3} RG 0.72 w");
            let mut any10 = false;
            let mut xi = 10usize;
            while (xi as f32) * mm < total_w {
                let x = xi as f32 * mm;
                let _ = writeln!(out, "{x:.2} 0 m {x:.2} {total_h:.2} l");
                any10 = true;
                xi += 10;
            }
            let mut yi = 10usize;
            while (yi as f32) * mm < total_h {
                let py = total_h - yi as f32 * mm;
                let _ = writeln!(out, "0 {py:.2} m {total_w:.2} {py:.2} l");
                any10 = true;
                yi += 10;
            }
            if any10 {
                out.push_str("S\n");
            }
            out.push_str("Q\n");
        }
    }
}

fn write_highlighters(
    out: &mut String,
    page: &PageState,
    opts: &ExportOptions,
    dark_theme: &Theme,
) {
    let has_hl_strokes = page
        .strokes
        .iter()
        .any(|s| s.tool == StrokeTool::Highlighter);
    let has_hl_shapes = page
        .shapes
        .iter()
        .any(|s| !s.proposed && matches!(s.kind, ShapeKind::Highlight { .. }));
    if !has_hl_strokes && !has_hl_shapes {
        return;
    }

    out.push_str("q /CovHL gs 1 J 1 j\n");
    let mut last_col: Option<[u8; 4]> = None;
    let mut last_wq: Option<u32> = None;
    for stroke in &page.strokes {
        if stroke.tool != StrokeTool::Highlighter || stroke.points.is_empty() {
            continue;
        }
        let col = resolve_export_color_for_page(stroke.color, page, opts, dark_theme);
        if stroke.style == StrokeStyle::Calligraphy {
            let (r, g, b) = rgb_f32(col);
            let _ = write!(out, "q {:.3} {:.3} {:.3} rg ", r, g, b);
            write_calligraphy_stroke_fill(out, page, stroke, opts.pressure_gamma);
            out.push_str("Q\n");
            last_col = None;
            last_wq = None;
            continue;
        }
        let wq = (stroke.base_width * 20.0).round() as u32;
        if last_col != Some(col) {
            let (r, g, b) = rgb_f32(col);
            let _ = write!(out, "{:.3} {:.3} {:.3} RG ", r, g, b);
            last_col = Some(col);
        }
        if last_wq != Some(wq) {
            let _ = write!(out, "{:.2} w ", stroke.base_width);
            last_wq = Some(wq);
        }
        write_pdf_dash_pattern(out, stroke.style, stroke.base_width);
        let (x0, y0) = to_pdf_xy(page, stroke.points[0].x, stroke.points[0].y);
        let _ = write!(out, "{:.2} {:.2} m", x0, y0);
        for pt in &stroke.points[1..] {
            let (px, py) = to_pdf_xy(page, pt.x, pt.y);
            let _ = write!(out, " {:.2} {:.2} l", px, py);
        }
        out.push_str(" S\n");
        if stroke.style != StrokeStyle::Solid {
            out.push_str("[] 0 d\n");
        }
    }

    for shape in &page.shapes {
        if shape.proposed {
            continue;
        }
        if let ShapeKind::Highlight { rect } = shape.kind {
            let col = resolve_export_color_for_page(shape.stroke_color, page, opts, dark_theme);
            let (r, g, b) = rgb_f32(col);
            let (x0, y_top) = to_pdf_xy(page, rect.x, rect.y);
            let y_bot = y_top - rect.h;
            let _ = writeln!(
                out,
                "{:.3} {:.3} {:.3} rg {:.2} {:.2} {:.2} {:.2} re f",
                r, g, b, x0, y_bot, rect.w, rect.h
            );
        }
    }
    out.push_str("Q\n");
}

fn write_invisible_ocr(out: &mut String, page: &PageState) {
    if !page.needs_invisible_ocr_layer || page.ocr_words.is_empty() {
        return;
    }
    out.push_str("q BT 3 Tr\n");
    for w in &page.ocr_words {
        if w.text.trim().is_empty() {
            continue;
        }
        let font_sz = w.font_size.unwrap_or((w.rect.h * 0.85).clamp(6.0, 28.0));
        let (px, py_bot) = to_pdf_xy(page, w.rect.x, w.rect.bottom());
        let _ = write!(out, "/CovSans {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm ", font_sz, px, py_bot);
        write_pdf_literal(out, &w.text);
        out.push_str(" Tj\n");
    }
    out.push_str("ET Q\n");
}

fn is_winansi_safe(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_ascii()
            || matches!(
                c,
                '°' | '±' | '×' | '÷' | '–' | '—' | '’' | '‘' | '“' | '”' | '\n' | '\r' | '\t'
            )
    })
}

/// Encodes an owned premultiplied RGBA `Pixmap` as a FlateDecode-compressed opaque `DeviceRGB`
/// Image XObject composited over `bg_rgba`, compacting RGBA -> RGB in-place with zero extra RAM.
fn add_rgb_pixmap_xobject_owned(pdf: &mut PdfDoc, pm: Pixmap, bg_rgba: [u8; 4]) -> ObjectId {
    let w = pm.width();
    let h = pm.height();
    let n = (w as usize) * (h as usize);
    let bg_r = bg_rgba[0] as u32;
    let bg_g = bg_rgba[1] as u32;
    let bg_b = bg_rgba[2] as u32;
    let mut buf = pm.take();
    let mut src = 0usize;
    let mut dst = 0usize;
    let end = n * 4;
    while src < end {
        let r = buf[src];
        let g = buf[src + 1];
        let b = buf[src + 2];
        let a = buf[src + 3];
        if a == 255 {
            buf[dst] = r;
            buf[dst + 1] = g;
            buf[dst + 2] = b;
        } else if a == 0 {
            buf[dst] = bg_rgba[0];
            buf[dst + 1] = bg_rgba[1];
            buf[dst + 2] = bg_rgba[2];
        } else {
            let inv = 255 - a as u32;
            buf[dst] = ((r as u32 + (bg_r * inv + 127) / 255).min(255)) as u8;
            buf[dst + 1] = ((g as u32 + (bg_g * inv + 127) / 255).min(255)) as u8;
            buf[dst + 2] = ((b as u32 + (bg_b * inv + 127) / 255).min(255)) as u8;
        }
        src += 4;
        dst += 3;
    }
    buf.truncate(dst);
    let mut stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => w as i64,
            "Height" => h as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8i64,
        },
        buf,
    );
    let _ = stream.compress();
    pdf.add_object(stream)
}

/// Finds the inclusive pixel bounding box `(min_x, min_y, max_x, max_y)` of all pixels with `alpha != 0`.
fn find_alpha_bbox(data: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let wu = w as usize;
    let hu = h as usize;
    let stride = wu * 4;

    let mut min_y = hu;
    for y in 0..hu {
        let row = &data[y * stride..(y + 1) * stride];
        if row.chunks_exact(4).any(|px| px[3] != 0) {
            min_y = y;
            break;
        }
    }
    if min_y == hu {
        return None;
    }

    let mut max_y = min_y;
    for y in (min_y..hu).rev() {
        let row = &data[y * stride..(y + 1) * stride];
        if row.chunks_exact(4).any(|px| px[3] != 0) {
            max_y = y;
            break;
        }
    }

    let mut min_x = wu;
    let mut max_x = 0usize;
    for y in min_y..=max_y {
        let row = &data[y * stride..(y + 1) * stride];
        let left_limit = min_x;
        for x in 0..left_limit {
            if row[x * 4 + 3] != 0 {
                min_x = x;
                if x > max_x {
                    max_x = x;
                }
                break;
            }
        }
        let right_start = max_x + 1;
        if right_start < wu {
            for x in (right_start..wu).rev() {
                if row[x * 4 + 3] != 0 {
                    max_x = x;
                    if x < min_x {
                        min_x = x;
                    }
                    break;
                }
            }
        }
        if min_x == 0 && max_x + 1 == wu {
            break;
        }
    }

    if min_x > max_x {
        return None;
    }
    Some((min_x as u32, min_y as u32, max_x as u32, max_y as u32))
}

/// Crops a premultiplied RGBA `Pixmap` to its tight non-zero-alpha bounding box (with 1px padding)
/// and encodes it as a lossless FlateDecode `DeviceRGB` Image XObject + `DeviceGray` `/SMask` using
/// a 256-entry fixed-point unpremultiply LUT and opaque fast path.
/// Returns `Some((xobj_id, crop_x, crop_y, crop_w, crop_h))` or `None` if fully transparent.
fn add_transparent_pixmap_xobject_cropped(
    pdf: &mut PdfDoc,
    pm: &Pixmap,
) -> Option<(ObjectId, u32, u32, u32, u32)> {
    let pw = pm.width();
    let ph = pm.height();
    let data = pm.data();
    let (min_x, min_y, max_x, max_y) = find_alpha_bbox(data, pw, ph)?;

    let cx0 = min_x.saturating_sub(1);
    let cy0 = min_y.saturating_sub(1);
    let cx1 = (max_x + 2).min(pw);
    let cy1 = (max_y + 2).min(ph);
    let cw = cx1 - cx0;
    let ch = cy1 - cy0;
    let n = (cw as usize) * (ch as usize);

    let mut rgb = Vec::with_capacity(n * 3);
    let mut alpha = Vec::with_capacity(n);
    let stride = (pw as usize) * 4;
    let row_bytes = (cw as usize) * 4;
    let x_byte_off = (cx0 as usize) * 4;

    for y in cy0..cy1 {
        let start = (y as usize) * stride + x_byte_off;
        for px in data[start..start + row_bytes].chunks_exact(4) {
            let a = px[3];
            alpha.push(a);
            if a == 0 {
                rgb.extend_from_slice(&[0, 0, 0]);
            } else if a == 255 {
                rgb.extend_from_slice(&px[..3]);
            } else {
                let scale = UNPREMUL_Q16[a as usize];
                rgb.push((((px[0] as u32) * scale + 32768) >> 16).min(255) as u8);
                rgb.push((((px[1] as u32) * scale + 32768) >> 16).min(255) as u8);
                rgb.push((((px[2] as u32) * scale + 32768) >> 16).min(255) as u8);
            }
        }
    }

    let mut smask_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => cw as i64,
            "Height" => ch as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8i64,
        },
        alpha,
    );
    let _ = smask_stream.compress();
    let smask_id = pdf.add_object(smask_stream);

    let mut img_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => cw as i64,
            "Height" => ch as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8i64,
            "SMask" => Object::Reference(smask_id),
        },
        rgb,
    );
    let _ = img_stream.compress();
    let img_id = pdf.add_object(img_stream);
    Some((img_id, cx0, cy0, cw, ch))
}

#[allow(clippy::too_many_arguments)]
fn write_accepted_fields(
    pdf: &mut PdfDoc,
    out: &mut String,
    page: &PageState,
    opts: &ExportOptions,
    dark_theme: &Theme,
    font_atlas: &FontAtlas,
    xobj_entries: &mut Vec<(String, ObjectId)>,
) -> Vec<OverflowNote> {
    let mut notes = Vec::new();
    let min_pt = opts.min_font_size_pt.clamp(4.0, 20.0);
    let default_ink = if opts.invert_dark {
        opts.dark_paper_fg
    } else {
        [20, 24, 32, 255]
    };
    let (ir, ig, ib) = rgb_f32(default_ink);
    let _ = writeln!(out, "q {:.3} {:.3} {:.3} rg {:.3} {:.3} {:.3} RG", ir, ig, ib, ir, ig, ib);

    let primary_note_id = if page.is_dynamic_note {
        page.fields.iter().find(|f| !f.deleted).map(|f| f.id.clone())
    } else {
        None
    };

    for (fidx, field) in page.fields.iter().enumerate() {
        if field.deleted {
            continue;
        }
        match field.field_type {
            FieldType::Checkbox => {
                if field.checked {
                    let r = field.rect;
                    let (x1, y1) = to_pdf_xy(page, r.x + r.w * 0.20, r.y + r.h * 0.52);
                    let (x2, y2) = to_pdf_xy(page, r.x + r.w * 0.44, r.y + r.h * 0.78);
                    let (x3, y3) = to_pdf_xy(page, r.x + r.w * 0.82, r.y + r.h * 0.24);
                    let _ = writeln!(
                        out,
                        "1.5 w 1 J 1 j {:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l S",
                        x1, y1, x2, y2, x3, y3
                    );
                }
            }
            _ => {
                if field.value.trim().is_empty() {
                    continue;
                }
                let is_primary_md_note = primary_note_id.as_ref() == Some(&field.id);
                let family = if opts.force_default_font {
                    FontFamilyHint::Sans
                } else {
                    field
                        .font_hint
                        .as_ref()
                        .map(|h| h.family)
                        .unwrap_or(FontFamilyHint::Sans)
                };
                let base_pt = field
                    .font_hint
                    .as_ref()
                    .map(|h| h.size_pt)
                    .unwrap_or_else(|| (field.rect.h * 0.65).clamp(8.0, 14.0));

                let needs_wysiwyg_xobj = is_primary_md_note
                    || field.has_math_content()
                    || field.has_rich_formatting()
                    || !is_winansi_safe(&field.value);

                let mut overflowed = false;

                if let Some(plot_spec) = field.plot.as_ref() {
                    // Unified Equation + 2D Vector Plot export:
                    // 1. Crisp 300 DPI LaTeX equation header in the top band
                    // 2. Sharp native PDF vector 2D coordinate plot in the lower band
                    // (NEVER leaks `handwritten_source`!)
                    let (header_pt, plot_pt) =
                        crate::render::plot::unified_plot_rects(field.rect);
                    let hdr_base_pt = field
                        .font_hint
                        .as_ref()
                        .map(|h| h.size_pt)
                        .unwrap_or_else(|| (header_pt.h * 0.55).clamp(8.0, 14.0));
                    let max_dim = header_pt.w.max(header_pt.h).max(1.0);
                    let dpi_scale = (300.0 / 72.0_f32).min(2400.0 / max_dim).max(1.5);
                    let pw = (header_pt.w * dpi_scale).ceil().clamp(8.0, 2400.0) as u32;
                    let ph = (header_pt.h * dpi_scale).ceil().clamp(8.0, 2400.0) as u32;
                    if let Some(mut pm) = Pixmap::new(pw, ph) {
                        let local_rect = Rect::new(0.0, 0.0, pw as f32, ph as f32);
                        let pad_x = (2.5 * dpi_scale).clamp(1.5, 24.0);
                        let math_col = field
                            .font_hint
                            .as_ref()
                            .and_then(|h| h.color)
                            .map(|c| resolve_export_color_for_page(c, page, opts, dark_theme))
                            .unwrap_or(default_ink);
                        draw_latex_field_rendered_styled(
                            &mut pm,
                            font_atlas,
                            &field.value,
                            local_rect,
                            pad_x,
                            (hdr_base_pt * dpi_scale).max(5.0),
                            (min_pt * dpi_scale).max(4.0),
                            math_col,
                            field.is_handwritten_math_style(),
                        );
                        if let Some((xobj_id, cx0, cy0, cw, ch)) =
                            add_transparent_pixmap_xobject_cropped(pdf, &pm)
                        {
                            let name = format!("CovFld{fidx}");
                            let (x0, y_top) = to_pdf_xy(page, header_pt.x, header_pt.y);
                            let inv_pw = header_pt.w / pw as f32;
                            let inv_ph = header_pt.h / ph as f32;
                            let sub_x0 = x0 + cx0 as f32 * inv_pw;
                            let sub_w = cw as f32 * inv_pw;
                            let sub_y_bot = y_top - (cy0 + ch) as f32 * inv_ph;
                            let sub_h = ch as f32 * inv_ph;
                            let _ = writeln!(
                                out,
                                "q {:.3} 0 0 {:.3} {:.3} {:.3} cm /{} Do Q",
                                sub_w, sub_h, sub_x0, sub_y_bot, name
                            );
                            xobj_entries.push((name, xobj_id));
                        }
                    }

                    // Native vector PDF 2D plot directly beneath the LaTeX header
                    crate::render::plot::emit_math_plot_pdf_vectors(
                        out,
                        &field.value,
                        plot_spec,
                        plot_pt,
                        |px, py| to_pdf_xy(page, px, py),
                        opts.invert_dark,
                    );

                    // Crisp outer 0px border around the unified equation + plot box
                    let (bx0, by_bot) = to_pdf_xy(page, field.rect.x, field.rect.bottom());
                    let (bx1, by_top) = to_pdf_xy(page, field.rect.right(), field.rect.y);
                    let (br, bg, bb) = if opts.invert_dark {
                        (0.42, 0.46, 0.54)
                    } else {
                        (0.72, 0.76, 0.82)
                    };
                    let _ = writeln!(
                        out,
                        "q {br:.3} {bg:.3} {bb:.3} RG 0.75 w {:.3} {:.3} {:.3} {:.3} re S Q",
                        bx0,
                        by_bot,
                        bx1 - bx0,
                        by_top - by_bot
                    );

                    // Invisible searchable text layer wrapped in `q ... Q`
                    let (tx, ty) = to_pdf_xy(page, header_pt.x + 2.0, header_pt.bottom() - 2.0);
                    let _ = write!(
                        out,
                        "q BT 3 Tr /CovSans {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm ",
                        hdr_base_pt.clamp(6.0, 14.0),
                        tx,
                        ty
                    );
                    write_pdf_literal(out, &field.value);
                    out.push_str(" Tj ET Q\n");
                } else if needs_wysiwyg_xobj {
                    // Render Markdown note / LaTeX / rich formatted / custom native font / Unicode fields
                    // using the EXACT same tiny-skia + fontdue + math renderer as the live canvas at 300 DPI!
                    let max_dim = field.rect.w.max(field.rect.h).max(1.0);
                    let dpi_scale = (300.0 / 72.0_f32).min(2400.0 / max_dim).max(1.5);
                    let pw = (field.rect.w * dpi_scale).ceil().clamp(8.0, 2400.0) as u32;
                    let ph = (field.rect.h * dpi_scale).ceil().clamp(8.0, 2400.0) as u32;
                    if let Some(mut pm) = Pixmap::new(pw, ph) {
                        let local_rect = Rect::new(0.0, 0.0, pw as f32, ph as f32);
                        let pad_x = (2.5 * dpi_scale).clamp(1.5, 24.0);
                        let inner_h = (ph as f32 - 4.0 * dpi_scale).max(4.0);
                        if is_primary_md_note {
                            // Export Obsidian dynamic note with crisp WYSIWYG Markdown (black text on white paper by default)
                            let mut print_theme = if opts.invert_dark {
                                dark_theme.clone()
                            } else {
                                Theme::light_default()
                            };
                            if !opts.invert_dark {
                                print_theme.fg = [20, 24, 32, 255];
                                print_theme.fg_muted = [92, 96, 108, 255];
                                print_theme.surface = [238, 240, 244, 255];
                                print_theme.accent = [28, 92, 184, 255];
                            }
                            crate::render::canvas::draw_obsidian_markdown_note(
                                &mut pm,
                                font_atlas,
                                field,
                                local_rect,
                                dpi_scale,
                                dpi_scale,
                                &print_theme,
                                opts.invert_dark,
                                false,
                                false,
                                0,
                                None,
                                None,
                            );
                        } else if field.has_math_content() {
                            let math_col = field
                                .font_hint
                                .as_ref()
                                .and_then(|h| h.color)
                                .map(|c| resolve_export_color_for_page(c, page, opts, dark_theme))
                                .unwrap_or(default_ink);
                            draw_latex_field_rendered_styled(
                                &mut pm,
                                font_atlas,
                                &field.value,
                                local_rect,
                                pad_x,
                                (base_pt * dpi_scale).max(5.0),
                                (min_pt * dpi_scale).max(4.0),
                                math_col,
                                field.is_handwritten_math_style(),
                            );
                        } else {
                            // If a dynamic note field had custom light/white text color, invert for white export
                            let mut patched_field;
                            let field_ref: &FillableField =
                                if page.is_dynamic_note && !opts.invert_dark {
                                    patched_field = field.clone();
                                    if let Some(fh) = patched_field.font_hint.as_mut() {
                                        if let Some(c) = fh.color {
                                            fh.color = Some(invert_light_ink_for_white_export(c));
                                        }
                                    }
                                    for sp in &mut patched_field.style_spans {
                                        if let Some(c) = sp.color {
                                            sp.color = Some(invert_light_ink_for_white_export(c));
                                        }
                                    }
                                    &patched_field
                                } else {
                                    field
                                };
                            let (did_ov, _) = draw_rich_field_content(
                                &mut pm,
                                font_atlas,
                                field_ref,
                                local_rect,
                                pad_x,
                                inner_h,
                                dpi_scale,
                                dpi_scale,
                                family,
                                base_pt,
                                min_pt,
                                default_ink,
                                opts.invert_dark,
                                dark_theme,
                                None,
                                None,
                            );
                            overflowed = did_ov;
                        }
                        if let Some((xobj_id, cx0, cy0, cw, ch)) =
                            add_transparent_pixmap_xobject_cropped(pdf, &pm)
                        {
                            let name = format!("CovFld{fidx}");
                            let (x0, y_top) = to_pdf_xy(page, field.rect.x, field.rect.y);
                            let inv_pw = field.rect.w / pw as f32;
                            let inv_ph = field.rect.h / ph as f32;
                            let sub_x0 = x0 + cx0 as f32 * inv_pw;
                            let sub_w = cw as f32 * inv_pw;
                            let sub_y_bot = y_top - (cy0 + ch) as f32 * inv_ph;
                            let sub_h = ch as f32 * inv_ph;
                            let _ = writeln!(
                                out,
                                "q {:.3} 0 0 {:.3} {:.3} {:.3} cm /{} Do Q",
                                sub_w, sub_h, sub_x0, sub_y_bot, name
                            );
                            xobj_entries.push((name, xobj_id));
                        }
                        // Invisible searchable text layer underneath so Ctrl+F / copy-paste still finds text
                        // (wrapped in `q ... Q` so `3 Tr` never leaks into subsequent visible text fields!)
                        let (tx, ty) = to_pdf_xy(page, field.rect.x + 2.0, field.rect.bottom() - 2.0);
                        let _ = write!(
                            out,
                            "q BT 3 Tr /CovSans {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm ",
                            base_pt.clamp(6.0, 14.0),
                            tx,
                            ty
                        );
                        write_pdf_literal(out, &field.value);
                        out.push_str(" Tj ET Q\n");
                    }
                } else {
                    // Standard plain ASCII/WinAnsi vector PDF text using EXACT FontAtlas metrics & wrapping
                    // so long text boxes export at their 100% full length and height matching the screen!
                    let pdf_font = match family {
                        FontFamilyHint::Serif => "/CovSerif",
                        FontFamilyHint::Monospace => "/CovMono",
                        FontFamilyHint::Sans => "/CovSans",
                    };
                    let pad_x = 2.5_f32;
                    let max_text_w = (field.rect.w - pad_x * 2.0).max(4.0);
                    let inner_h = (field.rect.h - 4.0).max(2.0);

                    let is_multiline = matches!(
                        field.field_type,
                        FieldType::MultiLineText | FieldType::DrawingMathBox
                    ) || (field.field_type == FieldType::TableCell
                        && (field.value.contains('\n')
                            || (measure_text_width(font_atlas, family, &field.value, base_pt)
                                > max_text_w
                                && field.rect.h >= base_pt * 1.9)));

                    if is_multiline {
                        let (fitted_pt, did_ov) = fit_wrapped_field_text(
                            font_atlas,
                            family,
                            &field.value,
                            max_text_w,
                            inner_h,
                            base_pt.max(min_pt),
                            min_pt,
                            1.0,
                        );
                        overflowed = did_ov;
                        let lines = wrap_lines(font_atlas.font(family), &field.value, fitted_pt, max_text_w);
                        let (ascent, descent, line_h) = font_atlas.line_metrics(family, fitted_pt);
                        let top_y = field.rect.y + 2.0;
                        let max_bottom = top_y + inner_h;

                        let _ = writeln!(out, "BT 0 Tr {} {:.2} Tf", pdf_font, fitted_pt);
                        for (idx, line) in lines.iter().enumerate() {
                            let baseline_y = top_y + ascent + idx as f32 * line_h;
                            if idx > 0 && baseline_y + descent > max_bottom + 1.0 {
                                overflowed = true;
                                break;
                            }
                            if baseline_y - ascent >= field.rect.bottom() {
                                overflowed = true;
                                break;
                            }
                            let (px, py) = to_pdf_xy(page, field.rect.x + pad_x, baseline_y);
                            // If Helvetica slightly exceeds box width on a full-width wrapped line,
                            // scale horizontally by a few percent (`Tz`) so every word fits cleanly without clipping.
                            let est_pdf_w = line.chars().count() as f32 * fitted_pt * 0.50;
                            let tz = if est_pdf_w > max_text_w + 2.0 && est_pdf_w > 1.0 {
                                ((max_text_w / est_pdf_w) * 100.0).clamp(82.0, 100.0)
                            } else {
                                100.0
                            };
                            let _ = write!(out, "{:.1} Tz 1 0 0 1 {:.2} {:.2} Tm ", tz, px, py);
                            write_pdf_literal(out, line);
                            out.push_str(" Tj\n");
                        }
                        out.push_str("100 Tz ET\n");
                    } else {
                        // Single-line text using exact FontAtlas metrics (matches screen 1:1!)
                        let fitted_pt = fit_font_size(
                            font_atlas.font(family),
                            &field.value,
                            max_text_w,
                            base_pt.max(min_pt),
                            min_pt,
                        );
                        let full_w = measure_text_width(font_atlas, family, &field.value, fitted_pt);
                        overflowed = full_w > max_text_w + 0.5;
                        let drawn_text: &str = if overflowed {
                            // O(L) incremental truncation of only what genuinely overflows past `max_text_w`
                            let size = fitted_pt.max(1.0);
                            let font_opt = font_atlas.font(family);
                            let fallback_char_w = 6.0 * (size / 7.0).max(1.0);
                            let mut acc_w = 0.0_f32;
                            let mut end_b = 0usize;
                            let mut first_end_b = 0usize;
                            for (bidx, ch) in field.value.char_indices() {
                                let next_b = bidx + ch.len_utf8();
                                if first_end_b == 0 {
                                    first_end_b = next_b;
                                }
                                let adv = match font_opt {
                                    Some(f) => f.metrics(ch, size).advance_width,
                                    None => fallback_char_w,
                                };
                                acc_w += adv;
                                if acc_w > max_text_w {
                                    break;
                                }
                                end_b = next_b;
                            }
                            if end_b == 0 {
                                &field.value[..first_end_b]
                            } else {
                                &field.value[..end_b]
                            }
                        } else {
                            &field.value
                        };
                        let (ascent, _descent, _lh) = font_atlas.line_metrics(family, fitted_pt);
                        let baseline_y =
                            field.rect.bottom() - ((field.rect.h - ascent) * 0.42).max(1.5);
                        let (px, py) = to_pdf_xy(page, field.rect.x + pad_x, baseline_y);
                        let _ = write!(
                            out,
                            "BT 0 Tr {} {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm ",
                            pdf_font, fitted_pt, px, py
                        );
                        write_pdf_literal(out, drawn_text);
                        out.push_str(" Tj ET\n");
                    }
                }

                // If field genuinely overflowed at min_pt, draw crisp `...` badge & attach clickable PDF comment note!
                if overflowed {
                    let badge_w = 18.0_f32.min(field.rect.w.max(12.0));
                    let badge_h = 10.0_f32.min(field.rect.h.max(8.0));
                    let bx = (field.rect.right() - badge_w - 1.0).max(field.rect.x);
                    let by = (field.rect.bottom() - badge_h - 1.0).max(field.rect.y);
                    let (px0, py_top) = to_pdf_xy(page, bx, by);
                    let py_bot = py_top - badge_h;
                    let _ = writeln!(
                        out,
                        "q 0.22 0.42 0.78 rg {:.2} {:.2} {:.2} {:.2} re f \
                         1 1 1 rg {:.2} {:.2} 1.6 1.6 re f {:.2} {:.2} 1.6 1.6 re f {:.2} {:.2} 1.6 1.6 re f Q",
                        px0,
                        py_bot,
                        badge_w,
                        badge_h,
                        px0 + badge_w * 0.24 - 0.8,
                        py_bot + badge_h * 0.5 - 0.8,
                        px0 + badge_w * 0.50 - 0.8,
                        py_bot + badge_h * 0.5 - 0.8,
                        px0 + badge_w * 0.76 - 0.8,
                        py_bot + badge_h * 0.5 - 0.8,
                    );
                    let title = field
                        .label
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|l| format!("Field: {}", l))
                        .unwrap_or_else(|| "Covalence Overflow Field".to_string());
                    notes.push(OverflowNote {
                        pdf_rect: [px0, py_bot, px0 + badge_w, py_top],
                        title,
                        contents: field.value.clone(),
                    });
                }
            }
        }
    }
    let _ = writeln!(out, "Q");
    notes
}

fn write_pdf_dash_pattern(out: &mut String, style: StrokeStyle, width: f32) {
    let w = width.max(0.8);
    match style {
        StrokeStyle::Dashed => {
            let _ = write!(out, "[{:.2} {:.2}] 0 d ", (w * 3.5).max(3.5), (w * 2.2).max(2.5));
        }
        StrokeStyle::Dotted => {
            let _ = write!(out, "[0.01 {:.2}] 0 d ", (w * 2.2).max(3.0));
        }
        StrokeStyle::Solid | StrokeStyle::Calligraphy => {}
    }
}

/// Emits a closed flat-angled calligraphy nib ribbon contour (`m l ... h f`) in PDF space.
fn write_calligraphy_stroke_fill(
    out: &mut String,
    page: &PageState,
    stroke: &Stroke,
    pressure_gamma: f32,
) {
    if stroke.points.is_empty() {
        return;
    }
    // 38° flat angled nib vector in PDF Y-up coordinates
    const NIB_COS: f32 = 0.788_010_8;
    const NIB_SIN: f32 = 0.615_661_5;
    let pts: Vec<(f32, f32, f32)> = stroke
        .points
        .iter()
        .map(|&sp| {
            let (px, py) = to_pdf_xy(page, sp.x, sp.y);
            let hw = (stroke.width_at(sp, pressure_gamma) * 0.68).max(0.6);
            (px, py, hw)
        })
        .collect();
    if pts.len() == 1 {
        let (x, y, hw) = pts[0];
        let nx = NIB_COS * hw;
        let ny = NIB_SIN * hw;
        let px = -NIB_SIN * (hw * 0.22);
        let py = NIB_COS * (hw * 0.22);
        let _ = writeln!(
            out,
            "{:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l {:.2} {:.2} l h f",
            x + nx + px,
            y + ny + py,
            x - nx + px,
            y - ny + py,
            x - nx - px,
            y - ny - py,
            x + nx - px,
            y + ny - py,
        );
        return;
    }
    for win in pts.windows(2) {
        let (x0, y0, hw0) = win[0];
        let (x1, y1, hw1) = win[1];
        let nx0 = NIB_COS * hw0;
        let ny0 = NIB_SIN * hw0;
        let nx1 = NIB_COS * hw1;
        let ny1 = NIB_SIN * hw1;
        let _ = writeln!(
            out,
            "{:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l {:.2} {:.2} l h f",
            x0 + nx0,
            y0 + ny0,
            x1 + nx1,
            y1 + ny1,
            x1 - nx1,
            y1 - ny1,
            x0 - nx0,
            y0 - ny0,
        );
    }
}

fn write_pen_strokes(
    out: &mut String,
    page: &PageState,
    opts: &ExportOptions,
    dark_theme: &Theme,
) {
    if !page
        .strokes
        .iter()
        .any(|s| s.tool == StrokeTool::Pen && !s.points.is_empty())
    {
        return;
    }
    out.push_str("q 1 J 1 j\n");
    let mut last_col: Option<[u8; 4]> = None;
    let mut last_wq: Option<u32> = None;

    for stroke in &page.strokes {
        if stroke.tool != StrokeTool::Pen || stroke.points.is_empty() {
            continue;
        }
        let col = resolve_export_color_for_page(stroke.color, page, opts, dark_theme);
        if stroke.style == StrokeStyle::Calligraphy {
            let (r, g, b) = rgb_f32(col);
            let _ = writeln!(out, "q {:.3} {:.3} {:.3} rg", r, g, b);
            write_calligraphy_stroke_fill(out, page, stroke, opts.pressure_gamma);
            out.push_str("Q\n");
            last_col = None;
            last_wq = None;
            continue;
        }
        if last_col != Some(col) {
            let (r, g, b) = rgb_f32(col);
            let _ = writeln!(out, "{:.3} {:.3} {:.3} RG", r, g, b);
            last_col = Some(col);
        }
        if stroke.style != StrokeStyle::Solid {
            // Dashed / Dotted: draw continuous polyline with PDF dash pattern at base width
            let w = stroke.base_width.max(0.5);
            let wq = (w * 20.0).round() as u32;
            if last_wq != Some(wq) {
                let _ = write!(out, "{:.2} w ", wq as f32 / 20.0);
                last_wq = Some(wq);
            }
            write_pdf_dash_pattern(out, stroke.style, w);
            let (x0, y0) = to_pdf_xy(page, stroke.points[0].x, stroke.points[0].y);
            let _ = write!(out, "{:.2} {:.2} m", x0, y0);
            if stroke.points.len() == 1 {
                let _ = write!(out, " {:.2} {:.2} l", x0 + 0.1, y0);
            } else {
                for b in &stroke.points[1..] {
                    let (bx, by) = to_pdf_xy(page, b.x, b.y);
                    let _ = write!(out, " {:.2} {:.2} l", bx, by);
                }
            }
            out.push_str(" S\n[] 0 d\n");
            continue;
        }
        if stroke.points.len() == 1 {
            let p = stroke.points[0];
            let w = stroke.width_at(p, opts.pressure_gamma).max(0.3);
            let wq = (w * 20.0).round() as u32;
            if last_wq != Some(wq) {
                let _ = write!(out, "{:.2} w ", wq as f32 / 20.0);
                last_wq = Some(wq);
            }
            let (px, py) = to_pdf_xy(page, p.x, p.y);
            let _ = writeln!(out, "{:.2} {:.2} m {:.2} {:.2} l S", px, py, px + 0.1, py);
            continue;
        }

        // Coalesce consecutive segments of equal quantized width (0.05 pt steps) into one `m l ... l S` subpath.
        let mut active_wq: Option<u32> = None;
        let mut prev_w = stroke.width_at(stroke.points[0], opts.pressure_gamma);
        let (mut prev_x, mut prev_y) = to_pdf_xy(page, stroke.points[0].x, stroke.points[0].y);

        for &b in &stroke.points[1..] {
            let cur_w = stroke.width_at(b, opts.pressure_gamma);
            let seg_w = (0.5 * (prev_w + cur_w)).max(0.3);
            let wq = (seg_w * 20.0).round() as u32;
            let (bx, by) = to_pdf_xy(page, b.x, b.y);

            if active_wq == Some(wq) {
                let _ = write!(out, " {:.2} {:.2} l", bx, by);
            } else {
                if active_wq.is_some() {
                    out.push_str(" S\n");
                }
                if last_wq != Some(wq) {
                    let _ = write!(out, "{:.2} w ", wq as f32 / 20.0);
                    last_wq = Some(wq);
                }
                let _ = write!(out, "{:.2} {:.2} m {:.2} {:.2} l", prev_x, prev_y, bx, by);
                active_wq = Some(wq);
            }

            prev_w = cur_w;
            prev_x = bx;
            prev_y = by;
        }
        if active_wq.is_some() {
            out.push_str(" S\n");
        }
    }
    out.push_str("Q\n");
}

fn write_accepted_shapes(
    out: &mut String,
    page: &PageState,
    opts: &ExportOptions,
    dark_theme: &Theme,
) {
    if !page
        .shapes
        .iter()
        .any(|s| !s.proposed && !matches!(s.kind, ShapeKind::Highlight { .. }))
    {
        return;
    }
    out.push_str("q 1 J 1 j\n");
    for shape in &page.shapes {
        // CRITICAL INVARIANT (Spec §4 & §9): never bake unaccepted proposed shapes into exported PDF!
        if shape.proposed || matches!(shape.kind, ShapeKind::Highlight { .. }) {
            continue;
        }
        write_single_shape(out, page, shape, opts, dark_theme);
    }
    out.push_str("Q\n");
}

fn write_single_shape(
    out: &mut String,
    page: &PageState,
    shape: &Shape,
    opts: &ExportOptions,
    dark_theme: &Theme,
) {
    let col = resolve_export_color_for_page(shape.stroke_color, page, opts, dark_theme);
    let (r, g, b) = rgb_f32(col);
    let _ = writeln!(
        out,
        "q {:.3} {:.3} {:.3} RG {:.2} w",
        r,
        g,
        b,
        shape.stroke_width.max(0.5)
    );
    write_pdf_dash_pattern(out, shape.stroke_style.for_shape(), shape.stroke_width.max(0.5));
    match &shape.kind {
        ShapeKind::Line { x1, y1, x2, y2 } => {
            let (ax, ay) = to_pdf_xy(page, *x1, *y1);
            let (bx, by) = to_pdf_xy(page, *x2, *y2);
            let _ = writeln!(out, "{:.2} {:.2} m {:.2} {:.2} l S", ax, ay, bx, by);
        }
        ShapeKind::Arrow {
            x1,
            y1,
            x2,
            y2,
            label,
            ..
        } => {
            let (ax, ay) = to_pdf_xy(page, *x1, *y1);
            let (bx, by) = to_pdf_xy(page, *x2, *y2);
            let _ = writeln!(out, "{:.2} {:.2} m {:.2} {:.2} l S", ax, ay, bx, by);
            let dx = bx - ax;
            let dy = by - ay;
            let len = (dx * dx + dy * dy).sqrt().max(1e-3);
            let ux = dx / len;
            let uy = dy / len;
            let head = (shape.stroke_width * 4.5).clamp(6.0, 14.0);
            let wing = head * 0.5;
            let lx = bx - ux * head - uy * wing;
            let ly = by - uy * head + ux * wing;
            let rx = bx - ux * head + uy * wing;
            let ry = by - uy * head - ux * wing;
            let _ = writeln!(
                out,
                "{:.3} {:.3} {:.3} rg {:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l h f",
                r, g, b, bx, by, lx, ly, rx, ry
            );
            if let Some(lbl) = label {
                if !lbl.is_empty() {
                    let mx = (ax + bx) * 0.5;
                    let my = (ay + by) * 0.5 + 4.0;
                    let _ = write!(out, "BT /CovSans 9 Tf 1 0 0 1 {:.2} {:.2} Tm ", mx, my);
                    write_pdf_literal(out, lbl);
                    out.push_str(" Tj ET\n");
                }
            }
        }
        ShapeKind::Rectangle {
            rect, label, fill, ..
        } => {
            let (x0, y_top) = to_pdf_xy(page, rect.x, rect.y);
            let y_bot = y_top - rect.h;
            if let Some(fc) = fill {
                let (fr, fg, fb) = rgb_f32(resolve_export_color_for_page(*fc, page, opts, dark_theme));
                if fc[3] < 245 {
                    let _ = writeln!(
                        out,
                        "q /CovFillGS gs {:.3} {:.3} {:.3} rg {:.2} {:.2} {:.2} {:.2} re f Q",
                        fr, fg, fb, x0, y_bot, rect.w, rect.h
                    );
                    let _ = writeln!(out, "{:.2} {:.2} {:.2} {:.2} re S", x0, y_bot, rect.w, rect.h);
                } else {
                    let _ = writeln!(
                        out,
                        "{:.3} {:.3} {:.3} rg {:.2} {:.2} {:.2} {:.2} re B",
                        fr, fg, fb, x0, y_bot, rect.w, rect.h
                    );
                }
            } else {
                let _ = writeln!(out, "{:.2} {:.2} {:.2} {:.2} re S", x0, y_bot, rect.w, rect.h);
            }
            if let Some(lbl) = label {
                if !lbl.is_empty() {
                    let _ = write!(
                        out,
                        "{:.3} {:.3} {:.3} rg BT /CovSans 10 Tf 1 0 0 1 {:.2} {:.2} Tm ",
                        r,
                        g,
                        b,
                        x0 + 6.0,
                        y_bot + rect.h * 0.5 - 3.5
                    );
                    write_pdf_literal(out, lbl);
                    out.push_str(" Tj ET\n");
                }
            }
        }
        ShapeKind::Ellipse { rect, label, fill } => {
            let cx = rect.x + rect.w * 0.5;
            let cy = rect.y + rect.h * 0.5;
            let (pcx, pcy) = to_pdf_xy(page, cx, cy);
            let rx = rect.w * 0.5;
            let ry = rect.h * 0.5;
            let k = 0.552_284_8_f32;
            let kx = rx * k;
            let ky = ry * k;
            let _ = writeln!(
                out,
                "{:.2} {:.2} m {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c h",
                pcx + rx, pcy,
                pcx + rx, pcy + ky, pcx + kx, pcy + ry, pcx, pcy + ry,
                pcx - kx, pcy + ry, pcx - rx, pcy + ky, pcx - rx, pcy,
                pcx - rx, pcy - ky, pcx - kx, pcy - ry, pcx, pcy - ry,
                pcx + kx, pcy - ry, pcx + rx, pcy - ky, pcx + rx, pcy,
            );
            if let Some(fc) = fill {
                let (fr, fg, fb) = rgb_f32(resolve_export_color_for_page(*fc, page, opts, dark_theme));
                if fc[3] < 245 {
                    let _ = writeln!(out, "q /CovFillGS gs {:.3} {:.3} {:.3} rg B Q", fr, fg, fb);
                } else {
                    let _ = writeln!(out, "{:.3} {:.3} {:.3} rg B", fr, fg, fb);
                }
            } else {
                out.push_str("S\n");
            }
            if let Some(lbl) = label {
                if !lbl.is_empty() {
                    let _ = write!(
                        out,
                        "{:.3} {:.3} {:.3} rg BT /CovSans 10 Tf 1 0 0 1 {:.2} {:.2} Tm ",
                        r,
                        g,
                        b,
                        pcx - (lbl.len() as f32 * 2.6),
                        pcy - 3.5
                    );
                    write_pdf_literal(out, lbl);
                    out.push_str(" Tj ET\n");
                }
            }
        }
        ShapeKind::CoordinateAxes {
            rect,
            x_min,
            x_max,
            y_min,
            y_max,
            grid_step,
            x_label,
            y_label,
        } => {
            let (x0, y_top) = to_pdf_xy(page, rect.x, rect.y);
            let y_bot = y_top - rect.h;
            let xr = (x_max - x_min).max(1e-3);
            let yr = (y_max - y_min).max(1e-3);
            let step = grid_step.max(0.5);

            if opts.invert_dark {
                out.push_str("q 0.30 0.34 0.40 RG 0.4 w\n");
            } else {
                out.push_str("q 0.85 0.88 0.92 RG 0.4 w\n");
            }
            let mut has_grid = false;
            let mut gx = (x_min / step).ceil() * step;
            while gx <= *x_max {
                let px = x0 + ((gx - x_min) / xr) * rect.w;
                let _ = writeln!(out, "{:.2} {:.2} m {:.2} {:.2} l", px, y_bot, px, y_top);
                has_grid = true;
                gx += step;
            }
            let mut gy = (y_min / step).ceil() * step;
            while gy <= *y_max {
                let py = y_bot + ((gy - y_min) / yr) * rect.h;
                let _ = writeln!(out, "{:.2} {:.2} m {:.2} {:.2} l", x0, py, x0 + rect.w, py);
                has_grid = true;
                gy += step;
            }
            if has_grid {
                out.push_str("S\n");
            }
            out.push_str("Q\n");

            let ox = x0 + ((0.0 - x_min) / xr).clamp(0.0, 1.0) * rect.w;
            let oy = y_bot + ((0.0 - y_min) / yr).clamp(0.0, 1.0) * rect.h;
            let _ = writeln!(
                out,
                "{:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} m {:.2} {:.2} l S",
                x0,
                oy,
                x0 + rect.w,
                oy,
                ox,
                y_bot,
                ox,
                y_top
            );
            if let Some(xl) = x_label {
                let _ = write!(
                    out,
                    "{:.3} {:.3} {:.3} rg BT /CovSans 9 Tf 1 0 0 1 {:.2} {:.2} Tm ",
                    r,
                    g,
                    b,
                    x0 + rect.w - 10.0,
                    oy + 4.0
                );
                write_pdf_literal(out, xl);
                out.push_str(" Tj ET\n");
            }
            if let Some(yl) = y_label {
                let _ = write!(
                    out,
                    "{:.3} {:.3} {:.3} rg BT /CovSans 9 Tf 1 0 0 1 {:.2} {:.2} Tm ",
                    r,
                    g,
                    b,
                    ox + 4.0,
                    y_top - 10.0
                );
                write_pdf_literal(out, yl);
                out.push_str(" Tj ET\n");
            }
        }
        ShapeKind::Highlight { .. } => {}
        ShapeKind::Polygon {
            points,
            closed,
            fill,
        } => {
            if let Some(first) = points.first() {
                let (x0, y0) = to_pdf_xy(page, first.x, first.y);
                let _ = writeln!(out, "{:.2} {:.2} m", x0, y0);
                for p in &points[1..] {
                    let (px, py) = to_pdf_xy(page, p.x, p.y);
                    let _ = writeln!(out, "{:.2} {:.2} l", px, py);
                }
                if *closed {
                    out.push_str("h\n");
                }
                if let Some(fc) = fill {
                    let (fr, fg, fb) = rgb_f32(resolve_export_color_for_page(*fc, page, opts, dark_theme));
                    if fc[3] < 245 {
                        let _ = writeln!(out, "q /CovFillGS gs {:.3} {:.3} {:.3} rg B Q", fr, fg, fb);
                    } else {
                        let _ = writeln!(out, "{:.3} {:.3} {:.3} rg B", fr, fg, fb);
                    }
                } else {
                    out.push_str("S\n");
                }
            }
        }
    }
    out.push_str("Q\n");
}

fn add_rgba_pixmap_xobject_full(pdf: &mut PdfDoc, pm: &Pixmap) -> ObjectId {
    let cw = pm.width();
    let ch = pm.height();
    let n = (cw as usize) * (ch as usize);
    let mut rgb = Vec::with_capacity(n * 3);
    let mut alpha = Vec::with_capacity(n);
    for px in pm.data().chunks_exact(4) {
        let a = px[3];
        alpha.push(a);
        if a == 0 {
            rgb.extend_from_slice(&[0, 0, 0]);
        } else if a == 255 {
            rgb.extend_from_slice(&px[..3]);
        } else {
            let scale = UNPREMUL_Q16[a as usize];
            rgb.push((((px[0] as u32) * scale + 32768) >> 16).min(255) as u8);
            rgb.push((((px[1] as u32) * scale + 32768) >> 16).min(255) as u8);
            rgb.push((((px[2] as u32) * scale + 32768) >> 16).min(255) as u8);
        }
    }
    let mut smask_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => cw as i64,
            "Height" => ch as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8i64,
        },
        alpha,
    );
    let _ = smask_stream.compress();
    let smask_id = pdf.add_object(smask_stream);

    let mut img_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => cw as i64,
            "Height" => ch as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8i64,
            "SMask" => Object::Reference(smask_id),
        },
        rgb,
    );
    let _ = img_stream.compress();
    pdf.add_object(img_stream)
}

fn crop_pixmap_uv(pm: &Pixmap, crop_uv: [f32; 4]) -> Option<Pixmap> {
    let pw = pm.width();
    let ph = pm.height();
    let x0 = ((crop_uv[0] * pw as f32).floor() as u32).min(pw.saturating_sub(1));
    let y0 = ((crop_uv[1] * ph as f32).floor() as u32).min(ph.saturating_sub(1));
    let x1 = ((crop_uv[2] * pw as f32).ceil() as u32).clamp(x0 + 1, pw);
    let y1 = ((crop_uv[3] * ph as f32).ceil() as u32).clamp(y0 + 1, ph);
    let cw = x1 - x0;
    let ch = y1 - y0;
    if x0 == 0 && y0 == 0 && cw == pw && ch == ph {
        return None;
    }
    let mut out = Pixmap::new(cw, ch)?;
    let src = pm.data();
    let dst = out.data_mut();
    let src_stride = (pw as usize) * 4;
    let dst_stride = (cw as usize) * 4;
    let x_off = (x0 as usize) * 4;
    for y in 0..ch as usize {
        let s0 = (y0 as usize + y) * src_stride + x_off;
        let d0 = y * dst_stride;
        dst[d0..d0 + dst_stride].copy_from_slice(&src[s0..s0 + dst_stride]);
    }
    Some(out)
}

fn write_placed_images_into_stream(
    pdf: &mut PdfDoc,
    page: &PageState,
    opts: &ExportOptions,
    out: &mut String,
    xobj_entries: &mut Vec<(String, ObjectId)>,
    extra_gs_entries: &mut Vec<(String, ObjectId)>,
) {
    let bg = if opts.invert_dark {
        opts.dark_paper_bg
    } else {
        [255, 255, 255, 255]
    };
    for (idx, pi) in page.placed_images.iter().enumerate() {
        let Ok(mut pm) = Pixmap::decode_png(&pi.png_bytes) else {
            continue;
        };
        let cuv = pi.normalized_crop_uv();
        if let Some(cropped) = crop_pixmap_uv(&pm, cuv) {
            pm = cropped;
        }
        if opts.invert_dark {
            invert_pixmap_for_dark_theme(&mut pm, opts.dark_paper_bg, opts.dark_paper_fg);
        }
        let has_alpha = pm.data().chunks_exact(4).any(|px| px[3] < 255);
        let img_id = if has_alpha {
            add_rgba_pixmap_xobject_full(pdf, &pm)
        } else {
            add_rgb_pixmap_xobject_owned(pdf, pm, bg)
        };
        let name = format!("CovImg{idx}");
        let (x0, y_top) = to_pdf_xy(page, pi.rect.x, pi.rect.y);
        let y_bot = y_top - pi.rect.h;
        let opacity = pi.opacity.clamp(0.05, 1.0);
        let gs_prefix = if opacity < 0.998 {
            let gs_name = format!("CovImgGS{idx}");
            let gs_id = pdf.add_object(dictionary! {
                "Type" => "ExtGState",
                "ca" => opacity,
                "CA" => opacity,
            });
            extra_gs_entries.push((gs_name.clone(), gs_id));
            format!("/{gs_name} gs ")
        } else {
            String::new()
        };
        if pi.rotation_deg.abs() > 0.01 {
            let cx = x0 + pi.rect.w * 0.5;
            let cy = y_bot + pi.rect.h * 0.5;
            let theta = (-pi.rotation_deg).to_radians();
            let (sin_t, cos_t) = theta.sin_cos();
            let a = pi.rect.w * cos_t;
            let b = pi.rect.w * sin_t;
            let c = -pi.rect.h * sin_t;
            let d = pi.rect.h * cos_t;
            let e = cx - 0.5 * (a + c);
            let f = cy - 0.5 * (b + d);
            let _ = writeln!(
                out,
                "q {}{:.4} {:.4} {:.4} {:.4} {:.3} {:.3} cm /{} Do Q",
                gs_prefix, a, b, c, d, e, f, name
            );
        } else {
            let _ = writeln!(
                out,
                "q {}{:.2} 0 0 {:.2} {:.2} {:.2} cm /{} Do Q",
                gs_prefix, pi.rect.w, pi.rect.h, x0, y_bot, name
            );
        }
        xobj_entries.push((name, img_id));
    }
}

fn rgb_f32(c: [u8; 4]) -> (f32, f32, f32) {
    (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0)
}

fn write_pdf_literal(out: &mut String, s: &str) {
    out.push('(');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '\n' | '\r' => out.push(' '),
            c if c.is_ascii() => out.push(c),
            '°' => out.push_str("\\260"),
            '±' => out.push_str("\\261"),
            '×' => out.push_str("\\327"),
            '÷' => out.push_str("\\367"),
            '–' | '—' => out.push('-'),
            '’' | '‘' => out.push('\''),
            '“' | '”' => out.push('"'),
            _ => out.push('?'),
        }
    }
    out.push(')');
}

/// Appends all pages from `other_pdf` onto `base_pdf` and writes the merged PDF atomically to `dest`.
pub fn merge_pdf_files(
    base_pdf: &Path,
    other_pdf: &Path,
    dest: &Path,
) -> Result<usize, ExportError> {
    let mut base = PdfDoc::load(base_pdf)?;
    let mut other = PdfDoc::load(other_pdf)?;
    other.renumber_objects_with(base.max_id + 1);
    let other_pages: Vec<ObjectId> = other.get_pages().into_values().collect();
    for (id, obj) in other.objects {
        base.objects.insert(id, obj);
    }
    base.max_id = base
        .objects
        .keys()
        .map(|(id, _)| *id)
        .max()
        .unwrap_or(base.max_id);

    let catalog_id = base
        .trailer
        .get(b"Root")
        .and_then(|o| o.as_reference())
        .map_err(|e| ExportError::Structure(format!("missing Root: {e}")))?;
    let pages_root_id = base
        .get_dictionary(catalog_id)
        .and_then(|d| d.get(b"Pages"))
        .and_then(|o| o.as_reference())
        .map_err(|e| ExportError::Structure(format!("missing Pages: {e}")))?;

    let mut all_kids: Vec<Object> = base
        .get_pages()
        .into_values()
        .map(Object::Reference)
        .collect();
    for pid in &other_pages {
        if let Ok(d) = base.get_object_mut(*pid).and_then(|o| o.as_dict_mut()) {
            d.set("Parent", Object::Reference(pages_root_id));
        }
        all_kids.push(Object::Reference(*pid));
    }
    let total = all_kids.len();
    if let Ok(pdict) = base
        .get_object_mut(pages_root_id)
        .and_then(|o| o.as_dict_mut())
    {
        pdict.set("Kids", Object::Array(all_kids));
        pdict.set("Count", Object::Integer(total as i64));
    }
    let tmp = dest.with_extension("pdf.covtmp");
    base.save(&tmp)?;
    fs::rename(&tmp, dest)?;
    Ok(total)
}

/// Extracts the specified 0-indexed pages from `src_pdf` into a new standalone PDF at `dest`.
pub fn split_pdf_pages(
    src_pdf: &Path,
    zero_based_pages: &[usize],
    dest: &Path,
) -> Result<usize, ExportError> {
    let mut doc = PdfDoc::load(src_pdf)?;
    let all_pages = doc.get_pages();
    let total = all_pages.len();
    let keep: std::collections::HashSet<u32> = zero_based_pages
        .iter()
        .copied()
        .filter(|&p| p < total)
        .map(|p| (p + 1) as u32)
        .collect();
    if keep.is_empty() {
        return Err(ExportError::Structure(
            "no valid page numbers to extract".into(),
        ));
    }
    let delete_list: Vec<u32> = (1..=total as u32)
        .filter(|p| !keep.contains(p))
        .collect();
    doc.delete_pages(&delete_list);
    let tmp = dest.with_extension("pdf.covtmp");
    doc.save(&tmp)?;
    fs::rename(&tmp, dest)?;
    Ok(keep.len())
}
