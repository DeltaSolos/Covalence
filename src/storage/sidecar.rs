use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::Path;

use thiserror::Error;

use crate::model::{
    Bookmark, DetectedImage, Document, FieldId, FieldSource, FieldType, FillableField,
    FontFamilyHint, FontHint, MarginExpansion, McpPolicy, OcrWord, PageGuide, PageKind, PageState,
    PlacedImage, ProposedFill, Rect, Shape, SideCanvasConfig, SideCanvasSide, Stroke, StrokePoint,
    StrokeTool, TextStyleSpan,
};

const MAGIC: &[u8; 4] = b"COVL";
const FORMAT_VERSION: u16 = 5;
const FLAG_ZSTD: u8 = 0x01;

#[derive(Debug, Error)]
pub enum SidecarError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid sidecar magic header")]
    InvalidMagic,
    #[error("unsupported sidecar version: {0}")]
    UnsupportedVersion(u16),
    #[error("corrupted sidecar payload: {0}")]
    Corrupted(String),
}

#[derive(Debug, Clone)]
pub struct SidecarData {
    pub orig_sha256: [u8; 32],
    pub last_export_sha256: Option<[u8; 32]>,
    pub export_guides: bool,
    pub auto_expand: bool,
    pub side_canvas: SideCanvasConfig,
    pub mcp_policy: McpPolicy,
    pub language: Option<String>,
    pub pages: Vec<PageState>,
    pub proposals: Vec<ProposedFill>,
    pub bookmarks: Vec<Bookmark>,
}

/// Saves compact versioned binary Sidecar Overlay (delta-packed strokes + optional zstd compression).
pub fn save_sidecar(doc: &Document, compress_zstd: bool) -> Result<(), SidecarError> {
    if let Some(parent) = doc.sidecar_path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut payload = Vec::with_capacity(4096);
    encode_payload(doc, &mut payload)?;

    let (flags, body) = if compress_zstd {
        let compressed = zstd::bulk::compress(&payload, 3)
            .map_err(|e| SidecarError::Corrupted(format!("zstd compress failed: {e}")))?;
        (FLAG_ZSTD, compressed)
    } else {
        (0u8, payload)
    };

    let tmp_path = doc.sidecar_path.with_extension("cov.tmp");
    {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(MAGIC)?;
        f.write_all(&FORMAT_VERSION.to_le_bytes())?;
        f.write_all(&[flags])?;
        f.write_all(&body)?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, &doc.sidecar_path)?;
    Ok(())
}

pub fn load_sidecar(path: &Path) -> Result<SidecarData, SidecarError> {
    let raw = fs::read(path)?;
    if raw.len() < 7 {
        return Err(SidecarError::Corrupted("file too short".into()));
    }
    if &raw[0..4] != MAGIC {
        return Err(SidecarError::InvalidMagic);
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version < 1 || version > FORMAT_VERSION {
        return Err(SidecarError::UnsupportedVersion(version));
    }
    let flags = raw[6];
    let body = &raw[7..];

    let payload = if (flags & FLAG_ZSTD) != 0 {
        zstd::stream::decode_all(body)
            .map_err(|e| SidecarError::Corrupted(format!("zstd decompress failed: {e}")))?
    } else {
        body.to_vec()
    };

    let mut cur = Cursor::new(payload.as_slice());
    decode_payload(&mut cur, version)
}

fn encode_payload(doc: &Document, w: &mut Vec<u8>) -> io::Result<()> {
    // Hashes
    w.write_all(&doc.orig_sha256)?;
    match doc.last_export_sha256 {
        Some(h) => {
            write_u8(w, 1)?;
            w.write_all(&h)?;
        }
        None => write_u8(w, 0)?,
    }

    // Document flags & settings
    let mut doc_flags = 0u8;
    if doc.export_guides {
        doc_flags |= 1 << 0;
    }
    if doc.auto_expand {
        doc_flags |= 1 << 1;
    }
    if doc.side_canvas.enabled {
        doc_flags |= 1 << 2;
    }
    if doc.side_canvas.side == SideCanvasSide::Left {
        doc_flags |= 1 << 3;
    }
    write_u8(w, doc_flags)?;
    write_f32(w, doc.side_canvas.width_pt)?;
    write_u8(
        w,
        match doc.mcp_policy {
            McpPolicy::Never => 0,
            McpPolicy::ThisDocument => 1,
            McpPolicy::Always => 2,
        },
    )?;

    // Pages
    write_varu32(w, doc.pages.len() as u32)?;
    for page in &doc.pages {
        encode_page(page, w)?;
    }

    // Pending Fill Proposals
    write_varu32(w, doc.proposals.len() as u32)?;
    for prop in &doc.proposals {
        write_str(w, &prop.id)?;
        write_str(w, &prop.field_id.0)?;
        write_varu32(w, prop.page_index as u32)?;
        write_str(w, &prop.value)?;
        match prop.checked {
            None => write_u8(w, 0)?,
            Some(false) => write_u8(w, 1)?,
            Some(true) => write_u8(w, 2)?,
        }
        write_opt_str(w, prop.rationale.as_deref())?;
        write_opt_str(w, prop.agent.as_deref())?;
    }

    // Format v3: per-document language
    write_opt_str(w, doc.language.as_deref())?;

    // Format v4: non-Vim user bookmarks
    write_varu32(w, doc.bookmarks.len() as u32)?;
    for bm in &doc.bookmarks {
        write_varu32(w, bm.page_index as u32)?;
        write_str(w, &bm.label)?;
    }

    Ok(())
}

fn decode_payload(r: &mut Cursor<&[u8]>, version: u16) -> Result<SidecarData, SidecarError> {
    let mut orig_sha256 = [0u8; 32];
    r.read_exact(&mut orig_sha256)?;
    let has_export = read_u8(r)?;
    let last_export_sha256 = if has_export != 0 {
        let mut h = [0u8; 32];
        r.read_exact(&mut h)?;
        Some(h)
    } else {
        None
    };

    let doc_flags = read_u8(r)?;
    let export_guides = (doc_flags & (1 << 0)) != 0;
    let auto_expand = (doc_flags & (1 << 1)) != 0;
    let side_canvas_enabled = (doc_flags & (1 << 2)) != 0;
    let side_canvas_side = if (doc_flags & (1 << 3)) != 0 {
        SideCanvasSide::Left
    } else {
        SideCanvasSide::Right
    };
    let side_canvas_width = read_f32(r)?;
    let mcp_policy = match read_u8(r)? {
        1 => McpPolicy::ThisDocument,
        2 => McpPolicy::Always,
        _ => McpPolicy::Never,
    };

    let page_count = read_varu32(r)? as usize;
    let mut pages = Vec::with_capacity(page_count.min(4096));
    for _ in 0..page_count {
        pages.push(decode_page(r, version)?);
    }

    let prop_count = read_varu32(r)? as usize;
    let mut proposals = Vec::with_capacity(prop_count.min(4096));
    for _ in 0..prop_count {
        let id = read_str(r)?;
        let field_id = FieldId(read_str(r)?);
        let page_index = read_varu32(r)? as usize;
        let value = read_str(r)?;
        let checked = match read_u8(r)? {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        };
        let rationale = read_opt_str(r)?;
        let agent = read_opt_str(r)?;
        proposals.push(ProposedFill {
            id,
            field_id,
            page_index,
            value,
            checked,
            rationale,
            agent,
        });
    }

    let language = if version >= 3 {
        read_opt_str(r)?
    } else {
        None
    };

    let bookmarks = if version >= 4 {
        let bm_count = read_varu32(r)? as usize;
        let mut bms = Vec::with_capacity(bm_count.min(4096));
        for _ in 0..bm_count {
            let page_index = read_varu32(r)? as usize;
            let label = read_str(r)?;
            bms.push(Bookmark { page_index, label });
        }
        bms
    } else {
        Vec::new()
    };

    Ok(SidecarData {
        orig_sha256,
        last_export_sha256,
        export_guides,
        auto_expand,
        side_canvas: SideCanvasConfig {
            enabled: side_canvas_enabled,
            side: side_canvas_side,
            width_pt: side_canvas_width,
        },
        mcp_policy,
        language,
        pages,
        proposals,
        bookmarks,
    })
}

fn encode_page(page: &PageState, w: &mut Vec<u8>) -> io::Result<()> {
    match page.kind {
        PageKind::Original { orig_page_index } => {
            write_u8(w, 0)?;
            write_varu32(w, orig_page_index as u32)?;
        }
        PageKind::BlankInserted { guide } => {
            write_u8(w, 1)?;
            write_u8(w, guide.to_u8())?;
        }
    }
    write_f32(w, page.base_width)?;
    write_f32(w, page.base_height)?;
    write_f32(w, page.margins.top)?;
    write_f32(w, page.margins.right)?;
    write_f32(w, page.margins.bottom)?;
    write_f32(w, page.margins.left)?;

    let mut pflags = 0u8;
    if page.scanned {
        pflags |= 1 << 0;
    }
    if page.needs_invisible_ocr_layer {
        pflags |= 1 << 1;
    }
    write_u8(w, pflags)?;

    // OCR words
    write_varu32(w, page.ocr_words.len() as u32)?;
    for ow in &page.ocr_words {
        write_str(w, &ow.text)?;
        write_rect(w, ow.rect)?;
        write_f32(w, ow.confidence)?;
        match ow.font_size {
            Some(sz) => {
                write_u8(w, 1)?;
                write_f32(w, sz)?;
            }
            None => write_u8(w, 0)?,
        }
        write_opt_str(w, ow.font_name.as_deref())?;
    }

    // Fillable Fields
    write_varu32(w, page.fields.len() as u32)?;
    for f in &page.fields {
        write_str(w, &f.id.0)?;
        write_varu32(w, f.page_index as u32)?;
        write_rect(w, f.rect)?;
        write_u8(w, f.field_type.to_u8())?;
        write_str(w, &f.value)?;
        let mut fflags = 0u8;
        if f.checked {
            fflags |= 1 << 0;
        }
        if f.user_modified {
            fflags |= 1 << 1;
        }
        if f.deleted {
            fflags |= 1 << 2;
        }
        if f.is_math {
            fflags |= 1 << 3;
        }
        write_u8(w, fflags)?;
        write_u8(w, f.source.to_u8())?;
        write_opt_str(w, f.label.as_deref())?;
        write_opt_str(w, f.prompt.as_deref())?;
        match &f.font_hint {
            Some(fh) => {
                write_u8(w, 1)?;
                write_u8(w, fh.family.to_u8())?;
                write_f32(w, fh.size_pt)?;
                write_opt_str(w, fh.pdf_font_name.as_deref())?;
            }
            None => write_u8(w, 0)?,
        }
    }

    // Delta-packed Vector Strokes (Spec §4: delta/packed [x, y, pressure, tilt])
    write_varu32(w, page.strokes.len() as u32)?;
    for s in &page.strokes {
        encode_stroke(s, w)?;
    }

    // Shapes (compact JSON per shape for flexible structured diagram primitives)
    write_varu32(w, page.shapes.len() as u32)?;
    for sh in &page.shapes {
        let json = serde_json::to_vec(sh)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_varu32(w, json.len() as u32)?;
        w.write_all(&json)?;
    }

    // Format v2: margin_guide + detected_images
    write_u8(w, page.margin_guide.to_u8())?;
    write_varu32(w, page.detected_images.len() as u32)?;
    for img in &page.detected_images {
        write_str(w, &img.id)?;
        write_varu32(w, img.page_index as u32)?;
        write_rect(w, img.rect)?;
        write_varu32(w, img.pixel_width)?;
        write_varu32(w, img.pixel_height)?;
        write_opt_str(w, img.caption.as_deref())?;
        write_u8(w, if img.is_full_page_scan { 1 } else { 0 })?;
    }

    // Format v3: single-page rotation, placed snippet images, and per-field handwritten stroke sources
    write_varu32(w, page.rotation_deg as u32)?;
    write_varu32(w, page.placed_images.len() as u32)?;
    for pi in &page.placed_images {
        write_str(w, &pi.id)?;
        write_rect(w, pi.rect)?;
        write_varu32(w, pi.width_px)?;
        write_varu32(w, pi.height_px)?;
        write_varu32(w, pi.png_bytes.len() as u32)?;
        w.write_all(&pi.png_bytes)?;
    }
    let hw_fields: Vec<(usize, &[Stroke])> = page
        .fields
        .iter()
        .enumerate()
        .filter_map(|(idx, f)| f.handwritten_source.as_deref().map(|s| (idx, s)))
        .collect();
    write_varu32(w, hw_fields.len() as u32)?;
    for (fidx, strokes) in hw_fields {
        write_varu32(w, fidx as u32)?;
        write_varu32(w, strokes.len() as u32)?;
        for s in strokes {
            encode_stroke(s, w)?;
        }
    }

    // Format v5: rich text formatting attributes (FontHint extras + per-range TextStyleSpans)
    let styled_fields: Vec<(usize, &FillableField)> = page
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.has_rich_formatting())
        .collect();
    write_varu32(w, styled_fields.len() as u32)?;
    for (fidx, f) in styled_fields {
        write_varu32(w, fidx as u32)?;
        let fh_json = serde_json::to_vec(&(&f.font_hint, &f.style_spans))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_varu32(w, fh_json.len() as u32)?;
        w.write_all(&fh_json)?;
    }

    Ok(())
}

fn decode_page(r: &mut Cursor<&[u8]>, version: u16) -> Result<PageState, SidecarError> {
    let kind = match read_u8(r)? {
        0 => PageKind::Original {
            orig_page_index: read_varu32(r)? as usize,
        },
        1 => PageKind::BlankInserted {
            guide: PageGuide::from_u8(read_u8(r)?),
        },
        other => return Err(SidecarError::Corrupted(format!("bad page kind {other}"))),
    };
    let base_width = read_f32(r)?;
    let base_height = read_f32(r)?;
    let margins = MarginExpansion {
        top: read_f32(r)?,
        right: read_f32(r)?,
        bottom: read_f32(r)?,
        left: read_f32(r)?,
    };
    let pflags = read_u8(r)?;
    let scanned = (pflags & (1 << 0)) != 0;
    let needs_invisible_ocr_layer = (pflags & (1 << 1)) != 0;

    let ow_count = read_varu32(r)? as usize;
    let mut ocr_words = Vec::with_capacity(ow_count.min(16384));
    for _ in 0..ow_count {
        let text = read_str(r)?;
        let rect = read_rect(r)?;
        let confidence = read_f32(r)?;
        let font_size = if read_u8(r)? != 0 {
            Some(read_f32(r)?)
        } else {
            None
        };
        let font_name = read_opt_str(r)?;
        ocr_words.push(OcrWord {
            text,
            rect,
            confidence,
            font_size,
            font_name,
        });
    }

    let f_count = read_varu32(r)? as usize;
    let mut fields = Vec::with_capacity(f_count.min(4096));
    for _ in 0..f_count {
        let id = FieldId(read_str(r)?);
        let page_index = read_varu32(r)? as usize;
        let rect = read_rect(r)?;
        let field_type = FieldType::from_u8(read_u8(r)?)
            .ok_or_else(|| SidecarError::Corrupted("invalid field_type".into()))?;
        let value = read_str(r)?;
        let fflags = read_u8(r)?;
        let source = FieldSource::from_u8(read_u8(r)?)
            .ok_or_else(|| SidecarError::Corrupted("invalid field_source".into()))?;
        let label = read_opt_str(r)?;
        let prompt = read_opt_str(r)?;
        let font_hint = if read_u8(r)? != 0 {
            let family = FontFamilyHint::from_u8(read_u8(r)?);
            let size_pt = read_f32(r)?;
            let pdf_font_name = read_opt_str(r)?;
            Some(FontHint::new(family, size_pt, pdf_font_name))
        } else {
            None
        };
        fields.push(FillableField {
            id,
            page_index,
            rect,
            field_type,
            value,
            checked: (fflags & (1 << 0)) != 0,
            label,
            prompt,
            font_hint,
            source,
            user_modified: (fflags & (1 << 1)) != 0,
            deleted: (fflags & (1 << 2)) != 0,
            is_math: (fflags & (1 << 3)) != 0,
            handwritten_source: None,
            style_spans: Vec::new(),
        });
    }

    let s_count = read_varu32(r)? as usize;
    let mut strokes = Vec::with_capacity(s_count.min(16384));
    for _ in 0..s_count {
        strokes.push(decode_stroke(r)?);
    }

    let sh_count = read_varu32(r)? as usize;
    let mut shapes = Vec::with_capacity(sh_count.min(4096));
    for _ in 0..sh_count {
        let len = read_varu32(r)? as usize;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        let sh: Shape = serde_json::from_slice(&buf)
            .map_err(|e| SidecarError::Corrupted(format!("bad shape json: {e}")))?;
        shapes.push(sh);
    }

    let (margin_guide, detected_images) = if version >= 2 {
        let mg = PageGuide::from_u8(read_u8(r)?);
        let img_count = read_varu32(r)? as usize;
        let mut imgs = Vec::with_capacity(img_count.min(2048));
        for _ in 0..img_count {
            let id = read_str(r)?;
            let page_index = read_varu32(r)? as usize;
            let rect = read_rect(r)?;
            let pixel_width = read_varu32(r)?;
            let pixel_height = read_varu32(r)?;
            let caption = read_opt_str(r)?;
            let is_full_page_scan = read_u8(r)? != 0;
            imgs.push(DetectedImage {
                id,
                page_index,
                rect,
                pixel_width,
                pixel_height,
                caption,
                is_full_page_scan,
            });
        }
        (mg, imgs)
    } else {
        (PageGuide::Blank, Vec::new())
    };

    let (rotation_deg, placed_images) = if version >= 3 {
        let rot = (read_varu32(r)? as u16) % 360;
        let pi_count = read_varu32(r)? as usize;
        let mut pis = Vec::with_capacity(pi_count.min(256));
        for _ in 0..pi_count {
            let id = read_str(r)?;
            let rect = read_rect(r)?;
            let width_px = read_varu32(r)?;
            let height_px = read_varu32(r)?;
            let len = read_varu32(r)? as usize;
            let mut png_bytes = vec![0u8; len];
            r.read_exact(&mut png_bytes)?;
            pis.push(PlacedImage {
                id,
                rect,
                width_px,
                height_px,
                png_bytes,
            });
        }
        let hw_count = read_varu32(r)? as usize;
        for _ in 0..hw_count {
            let fidx = read_varu32(r)? as usize;
            let sc = read_varu32(r)? as usize;
            let mut hw_strokes = Vec::with_capacity(sc.min(1024));
            for _ in 0..sc {
                hw_strokes.push(decode_stroke(r)?);
            }
            if let Some(f) = fields.get_mut(fidx) {
                f.handwritten_source = Some(hw_strokes);
            }
        }
        (rot, pis)
    } else {
        (0, Vec::new())
    };

    if version >= 5 {
        let styled_count = read_varu32(r)? as usize;
        for _ in 0..styled_count {
            let fidx = read_varu32(r)? as usize;
            let len = read_varu32(r)? as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf)?;
            if let Ok((fh, spans)) =
                serde_json::from_slice::<(Option<FontHint>, Vec<TextStyleSpan>)>(&buf)
            {
                if let Some(f) = fields.get_mut(fidx) {
                    if fh.is_some() {
                        f.font_hint = fh;
                    }
                    f.style_spans = spans;
                }
            }
        }
    }

    Ok(PageState {
        kind,
        base_width,
        base_height,
        margins,
        margin_guide,
        rotation_deg,
        scanned,
        needs_invisible_ocr_layer,
        ocr_words,
        fields,
        detected_images,
        placed_images,
        strokes,
        shapes,
    })
}

/// Fixed-point delta encoding for dense stylus strokes:
/// Quantizes coordinates to 0.1 pt (i32 zigzag varint deltas), pressure to u16 (0..65535 delta),
/// tilt to i16 tenths of degree delta.
const POS_SCALE: f32 = 10.0;
const PRES_SCALE: f32 = 65535.0;
const TILT_SCALE: f32 = 10.0;

fn encode_stroke(s: &Stroke, w: &mut Vec<u8>) -> io::Result<()> {
    w.write_all(&s.id.to_le_bytes())?;
    write_varu32(w, s.page_index as u32)?;
    write_u8(w, s.tool.to_u8())?;
    w.write_all(&s.color)?;
    write_f32(w, s.base_width)?;
    write_varu32(w, s.points.len() as u32)?;

    let mut prev_x = 0_i32;
    let mut prev_y = 0_i32;
    let mut prev_p = 0_i32;
    let mut prev_tx = 0_i32;
    let mut prev_ty = 0_i32;

    for pt in &s.points {
        let qx = (pt.x * POS_SCALE).round() as i32;
        let qy = (pt.y * POS_SCALE).round() as i32;
        let qp = (pt.pressure.clamp(0.0, 1.0) * PRES_SCALE).round() as i32;
        let qtx = (pt.tilt_x.clamp(-90.0, 90.0) * TILT_SCALE).round() as i32;
        let qty = (pt.tilt_y.clamp(-90.0, 90.0) * TILT_SCALE).round() as i32;

        write_vari32(w, qx - prev_x)?;
        write_vari32(w, qy - prev_y)?;
        write_vari32(w, qp - prev_p)?;
        write_vari32(w, qtx - prev_tx)?;
        write_vari32(w, qty - prev_ty)?;

        prev_x = qx;
        prev_y = qy;
        prev_p = qp;
        prev_tx = qtx;
        prev_ty = qty;
    }
    Ok(())
}

fn decode_stroke(r: &mut Cursor<&[u8]>) -> Result<Stroke, SidecarError> {
    let mut id_bytes = [0u8; 8];
    r.read_exact(&mut id_bytes)?;
    let id = u64::from_le_bytes(id_bytes);
    let page_index = read_varu32(r)? as usize;
    let tool = StrokeTool::from_u8(read_u8(r)?)
        .ok_or_else(|| SidecarError::Corrupted("invalid stroke tool".into()))?;
    let mut color = [0u8; 4];
    r.read_exact(&mut color)?;
    let base_width = read_f32(r)?;
    let n = read_varu32(r)? as usize;

    let mut points = Vec::with_capacity(n.min(65536));
    let mut prev_x = 0_i32;
    let mut prev_y = 0_i32;
    let mut prev_p = 0_i32;
    let mut prev_tx = 0_i32;
    let mut prev_ty = 0_i32;

    for _ in 0..n {
        prev_x += read_vari32(r)?;
        prev_y += read_vari32(r)?;
        prev_p += read_vari32(r)?;
        prev_tx += read_vari32(r)?;
        prev_ty += read_vari32(r)?;

        points.push(StrokePoint::new(
            prev_x as f32 / POS_SCALE,
            prev_y as f32 / POS_SCALE,
            (prev_p as f32 / PRES_SCALE).clamp(0.0, 1.0),
            prev_tx as f32 / TILT_SCALE,
            prev_ty as f32 / TILT_SCALE,
        ));
    }

    Ok(Stroke {
        id,
        page_index,
        tool,
        color,
        base_width,
        points,
    })
}

fn write_u8(w: &mut Vec<u8>, v: u8) -> io::Result<()> {
    w.write_all(&[v])
}

fn read_u8(r: &mut Cursor<&[u8]>) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn write_f32(w: &mut Vec<u8>, v: f32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn read_f32(r: &mut Cursor<&[u8]>) -> io::Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}

fn write_rect(w: &mut Vec<u8>, rect: Rect) -> io::Result<()> {
    write_f32(w, rect.x)?;
    write_f32(w, rect.y)?;
    write_f32(w, rect.w)?;
    write_f32(w, rect.h)
}

fn read_rect(r: &mut Cursor<&[u8]>) -> io::Result<Rect> {
    Ok(Rect::new(
        read_f32(r)?,
        read_f32(r)?,
        read_f32(r)?,
        read_f32(r)?,
    ))
}

fn write_varu32(w: &mut Vec<u8>, mut v: u32) -> io::Result<()> {
    while v >= 0x80 {
        w.write_all(&[((v as u8) & 0x7F) | 0x80])?;
        v >>= 7;
    }
    w.write_all(&[v as u8])
}

fn read_varu32(r: &mut Cursor<&[u8]>) -> Result<u32, SidecarError> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let b = read_u8(r)?;
        result |= ((b & 0x7F) as u32) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(SidecarError::Corrupted("varu32 overflow".into()))
}

fn write_vari32(w: &mut Vec<u8>, v: i32) -> io::Result<()> {
    let zz = ((v << 1) ^ (v >> 31)) as u32;
    write_varu32(w, zz)
}

fn read_vari32(r: &mut Cursor<&[u8]>) -> Result<i32, SidecarError> {
    let zz = read_varu32(r)?;
    Ok(((zz >> 1) as i32) ^ (-((zz & 1) as i32)))
}

fn write_str(w: &mut Vec<u8>, s: &str) -> io::Result<()> {
    let b = s.as_bytes();
    write_varu32(w, b.len() as u32)?;
    w.write_all(b)
}

fn read_str(r: &mut Cursor<&[u8]>) -> Result<String, SidecarError> {
    let len = read_varu32(r)? as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| SidecarError::Corrupted(format!("invalid utf8: {e}")))
}

fn write_opt_str(w: &mut Vec<u8>, s: Option<&str>) -> io::Result<()> {
    match s {
        Some(v) => {
            write_u8(w, 1)?;
            write_str(w, v)
        }
        None => write_u8(w, 0),
    }
}

fn read_opt_str(r: &mut Cursor<&[u8]>) -> Result<Option<String>, SidecarError> {
    if read_u8(r)? != 0 {
        Ok(Some(read_str(r)?))
    } else {
        Ok(None)
    }
}
