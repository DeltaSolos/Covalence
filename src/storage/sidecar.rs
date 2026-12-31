use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use thiserror::Error;

use crate::model::{
    AnnotationLayer, Bookmark, DetectedImage, Document, FieldId, FieldSource, FieldType,
    FillableField, FontFamilyHint, FontHint, MarginExpansion, MathPlotSpec, McpPolicy, OcrWord,
    PageCrop, PageGuide, PageKind, PageState, PlacedImage, ProposedFill, Rect, Shape,
    SideCanvasConfig, SideCanvasSide, Stroke, StrokePoint, StrokeStyle, StrokeTool, TextStyleSpan,
};

const MAGIC: &[u8; 4] = b"COVL";
const FORMAT_VERSION: u16 = 5;
const FLAG_ZSTD: u8 = 0x01;
const ZSTD_LEVEL: i32 = 1;
const MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

thread_local! {
    static ZSTD_COMP: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
    static ZSTD_DECOMP: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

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
    pub layers: Vec<AnnotationLayer>,
    pub active_layer_id: u32,
}

fn estimate_payload_size(doc: &Document) -> usize {
    let mut est = 128usize
        + doc.proposals.len() * 64
        + doc.bookmarks.len() * 24;
    for page in &doc.pages {
        est += 64
            + page.ocr_words.len() * 32
            + page.shapes.len() * 128
            + page.detected_images.len() * 48;
        for f in &page.fields {
            est += 64 + f.value.len();
            if let Some(hw) = f.handwritten_source.as_deref() {
                for s in hw {
                    est += 24 + s.points.len() * 7;
                }
            }
            if f.has_rich_formatting() {
                est += 128 + f.style_spans.len() * 96;
            }
            if f.plot.is_some() {
                est += 96;
            }
        }
        for s in &page.strokes {
            est += 24 + s.points.len() * 7;
        }
        for pi in &page.placed_images {
            est += 48 + pi.png_bytes.len();
        }
    }
    est.max(1024)
}

fn compress_zstd(payload: &[u8]) -> Result<Vec<u8>, SidecarError> {
    ZSTD_COMP.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                zstd::bulk::Compressor::new(ZSTD_LEVEL)
                    .map_err(|e| SidecarError::Corrupted(format!("zstd init failed: {e}")))?,
            );
        }
        slot.as_mut()
            .unwrap()
            .compress(payload)
            .map_err(|e| SidecarError::Corrupted(format!("zstd compress failed: {e}")))
    })
}

fn decompress_zstd(body: &[u8]) -> Result<Vec<u8>, SidecarError> {
    if let Ok(Some(sz)) = zstd::zstd_safe::get_frame_content_size(body) {
        if sz <= MAX_DECOMPRESSED_BYTES {
            let cap = sz as usize;
            let bulk_res = ZSTD_DECOMP.with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.is_none() {
                    *slot = Some(
                        zstd::bulk::Decompressor::new()
                            .map_err(|e| SidecarError::Corrupted(format!("zstd init failed: {e}")))?,
                    );
                }
                slot.as_mut()
                    .unwrap()
                    .decompress(body, cap)
                    .map_err(|e| SidecarError::Corrupted(format!("zstd decompress failed: {e}")))
            });
            if bulk_res.is_ok() {
                return bulk_res;
            }
        }
    }
    zstd::stream::decode_all(body)
        .map_err(|e| SidecarError::Corrupted(format!("zstd decompress failed: {e}")))
}

/// Saves compact versioned binary Sidecar Overlay (delta-packed strokes + optional zstd compression).
pub fn save_sidecar(doc: &Document, compress_zstd_flag: bool) -> Result<(), SidecarError> {
    if let Some(parent) = doc.sidecar_path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut payload = Vec::with_capacity(estimate_payload_size(doc));
    encode_payload(doc, &mut payload)?;

    let (flags, body) = if compress_zstd_flag {
        (FLAG_ZSTD, compress_zstd(&payload)?)
    } else {
        (0u8, payload)
    };

    let ver = FORMAT_VERSION.to_le_bytes();
    let header = [MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], ver[0], ver[1], flags];

    let tmp_path = doc.sidecar_path.with_extension("cov.tmp");
    {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(&header)?;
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

    let decompressed: Vec<u8>;
    let payload: &[u8] = if (flags & FLAG_ZSTD) != 0 {
        decompressed = decompress_zstd(body)?;
        &decompressed
    } else {
        body
    };

    let mut reader = ByteReader::new(payload);
    decode_payload(&mut reader, version)
}

fn encode_payload(doc: &Document, w: &mut Vec<u8>) -> Result<(), SidecarError> {
    let mut json_buf = Vec::with_capacity(256);

    // Hashes
    w.extend_from_slice(&doc.orig_sha256);
    match doc.last_export_sha256 {
        Some(h) => {
            w.push(1);
            w.extend_from_slice(&h);
        }
        None => w.push(0),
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
    w.push(doc_flags);
    write_f32(w, doc.side_canvas.width_pt);
    w.push(match doc.mcp_policy {
        McpPolicy::Never => 0,
        McpPolicy::ThisDocument => 1,
        McpPolicy::Always => 2,
    });

    // Pages
    write_varu32(w, doc.pages.len() as u32);
    for page in &doc.pages {
        encode_page(page, w, &mut json_buf)?;
    }

    // Pending Fill Proposals
    write_varu32(w, doc.proposals.len() as u32);
    for prop in &doc.proposals {
        write_str(w, &prop.id);
        write_str(w, &prop.field_id.0);
        write_varu32(w, prop.page_index as u32);
        write_str(w, &prop.value);
        w.push(match prop.checked {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
        write_opt_str(w, prop.rationale.as_deref());
        write_opt_str(w, prop.agent.as_deref());
    }

    // Format v3: per-document language
    write_opt_str(w, doc.language.as_deref());

    // Format v4: non-Vim user bookmarks
    write_varu32(w, doc.bookmarks.len() as u32);
    for bm in &doc.bookmarks {
        write_varu32(w, bm.page_index as u32);
        write_str(w, &bm.label);
    }

    // Backwards-compatible Format v5 trailing extension block (`EXT3`):
    // Persists non-zero per-page `PageCrop`, `Document::layers` + `active_layer_id`, and non-zero
    // per-object `layer_id` assignments without breaking existing v5 sidecars.
    let has_any_crop = doc.pages.iter().any(|p| !p.crop.is_zero());
    let has_non_default_layers = doc.active_layer_id != 0
        || doc.layers.len() != 1
        || doc
            .layers
            .first()
            .is_none_or(|l| *l != AnnotationLayer::default_main());
    let has_any_layer_assignment = doc.pages.iter().any(|p| {
        p.strokes.iter().any(|s| s.layer_id != 0)
            || p.shapes.iter().any(|sh| sh.layer_id != 0)
            || p.fields.iter().any(|f| f.layer_id != 0)
            || p.placed_images.iter().any(|im| im.layer_id != 0)
    });
    if has_any_crop || has_non_default_layers || has_any_layer_assignment {
        w.extend_from_slice(b"EXT3");
        // 1. Non-zero page crops
        let cropped_pages: Vec<(usize, PageCrop)> = doc
            .pages
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.crop.is_zero())
            .map(|(i, p)| (i, p.crop))
            .collect();
        write_varu32(w, cropped_pages.len() as u32);
        for (pidx, c) in cropped_pages {
            write_varu32(w, pidx as u32);
            write_f32(w, c.top);
            write_f32(w, c.right);
            write_f32(w, c.bottom);
            write_f32(w, c.left);
        }
        // 2. Document layers & active_layer_id
        write_varu32(w, doc.active_layer_id);
        write_varu32(w, doc.layers.len() as u32);
        for l in &doc.layers {
            write_varu32(w, l.id);
            write_str(w, &l.name);
            let mut lflags = 0u8;
            if l.visible {
                lflags |= 1 << 0;
            }
            if l.locked {
                lflags |= 1 << 1;
            }
            if l.export {
                lflags |= 1 << 2;
            }
            w.push(lflags);
        }
        // 3. Per-page non-zero layer_id assignments (sparse)
        let mut stroke_assigns = Vec::new();
        let mut shape_assigns = Vec::new();
        let mut field_assigns = Vec::new();
        let mut img_assigns = Vec::new();
        for (pidx, p) in doc.pages.iter().enumerate() {
            for (i, s) in p.strokes.iter().enumerate() {
                if s.layer_id != 0 {
                    stroke_assigns.push((pidx as u32, i as u32, s.layer_id));
                }
            }
            for (i, sh) in p.shapes.iter().enumerate() {
                if sh.layer_id != 0 {
                    shape_assigns.push((pidx as u32, i as u32, sh.layer_id));
                }
            }
            for (i, f) in p.fields.iter().enumerate() {
                if f.layer_id != 0 {
                    field_assigns.push((pidx as u32, i as u32, f.layer_id));
                }
            }
            for (i, im) in p.placed_images.iter().enumerate() {
                if im.layer_id != 0 {
                    img_assigns.push((pidx as u32, i as u32, im.layer_id));
                }
            }
        }
        for list in [&stroke_assigns, &shape_assigns, &field_assigns, &img_assigns] {
            write_varu32(w, list.len() as u32);
            for &(pidx, obj_idx, lid) in list {
                write_varu32(w, pidx);
                write_varu32(w, obj_idx);
                write_varu32(w, lid);
            }
        }
    }

    // Backwards-compatible Format v5 image transform extension (`IMG4`):
    // Persists per-PlacedImage `rotation_deg`, `opacity`, and `crop_uv` sparsely when non-default.
    let mut img_transforms = Vec::new();
    for (pidx, p) in doc.pages.iter().enumerate() {
        for (i, im) in p.placed_images.iter().enumerate() {
            if im.has_non_default_transform() {
                img_transforms.push((
                    pidx as u32,
                    i as u32,
                    im.rotation_deg,
                    im.opacity.clamp(0.05, 1.0),
                    im.normalized_crop_uv(),
                ));
            }
        }
    }
    if !img_transforms.is_empty() {
        w.extend_from_slice(b"IMG4");
        write_varu32(w, img_transforms.len() as u32);
        for (pidx, idx, rot, op, cuv) in img_transforms {
            write_varu32(w, pidx);
            write_varu32(w, idx);
            write_f32(w, rot);
            write_f32(w, op);
            write_f32(w, cuv[0]);
            write_f32(w, cuv[1]);
            write_f32(w, cuv[2]);
            write_f32(w, cuv[3]);
        }
    }

    Ok(())
}

fn decode_payload(r: &mut ByteReader<'_>, version: u16) -> Result<SidecarData, SidecarError> {
    let orig_sha256 = r.read_array::<32>()?;
    let has_export = r.read_u8()?;
    let last_export_sha256 = if has_export != 0 {
        Some(r.read_array::<32>()?)
    } else {
        None
    };

    let doc_flags = r.read_u8()?;
    let export_guides = (doc_flags & (1 << 0)) != 0;
    let auto_expand = (doc_flags & (1 << 1)) != 0;
    let side_canvas_enabled = (doc_flags & (1 << 2)) != 0;
    let side_canvas_side = if (doc_flags & (1 << 3)) != 0 {
        SideCanvasSide::Left
    } else {
        SideCanvasSide::Right
    };
    let side_canvas_width = r.read_f32()?;
    let mcp_policy = match r.read_u8()? {
        1 => McpPolicy::ThisDocument,
        2 => McpPolicy::Always,
        _ => McpPolicy::Never,
    };

    let page_count = r.read_varu32()? as usize;
    let mut pages = Vec::with_capacity(page_count.min(4096));
    for _ in 0..page_count {
        pages.push(decode_page(r, version)?);
    }

    let prop_count = r.read_varu32()? as usize;
    let mut proposals = Vec::with_capacity(prop_count.min(4096));
    for _ in 0..prop_count {
        let id = r.read_str()?;
        let field_id = FieldId(r.read_str()?);
        let page_index = r.read_varu32()? as usize;
        let value = r.read_str()?;
        let checked = match r.read_u8()? {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        };
        let rationale = r.read_opt_str()?;
        let agent = r.read_opt_str()?;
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
        r.read_opt_str()?
    } else {
        None
    };

    let bookmarks = if version >= 4 {
        let bm_count = r.read_varu32()? as usize;
        let mut bms = Vec::with_capacity(bm_count.min(4096));
        for _ in 0..bm_count {
            let page_index = r.read_varu32()? as usize;
            let label = r.read_str()?;
            bms.push(Bookmark { page_index, label });
        }
        bms
    } else {
        Vec::new()
    };

    let mut layers = vec![AnnotationLayer::default_main()];
    let mut active_layer_id = 0u32;

    if version >= 5 && r.remaining() >= 4 && r.peek_bytes(4) == Some(b"EXT3") {
        let _ = r.read_bytes(4)?;
        let crop_count = r.read_varu32()? as usize;
        for _ in 0..crop_count {
            let pidx = r.read_varu32()? as usize;
            let mut crop = PageCrop {
                top: r.read_f32()?,
                right: r.read_f32()?,
                bottom: r.read_f32()?,
                left: r.read_f32()?,
            };
            if let Some(pg) = pages.get_mut(pidx) {
                crop.clamp_for_base(pg.effective_base_width(), pg.effective_base_height());
                pg.crop = crop;
            }
        }
        active_layer_id = r.read_varu32()?;
        let layer_count = r.read_varu32()? as usize;
        if layer_count > 0 {
            layers.clear();
            layers.reserve(layer_count.min(256));
            for _ in 0..layer_count {
                let id = r.read_varu32()?;
                let name = r.read_str()?;
                let lflags = r.read_u8()?;
                layers.push(AnnotationLayer {
                    id,
                    name,
                    visible: (lflags & (1 << 0)) != 0,
                    locked: (lflags & (1 << 1)) != 0,
                    export: (lflags & (1 << 2)) != 0,
                });
            }
        }
        if !layers.iter().any(|l| l.id == active_layer_id) {
            active_layer_id = layers.first().map_or(0, |l| l.id);
        }
        let s_assigns = r.read_varu32()? as usize;
        for _ in 0..s_assigns {
            let pidx = r.read_varu32()? as usize;
            let idx = r.read_varu32()? as usize;
            let lid = r.read_varu32()?;
            if let Some(s) = pages.get_mut(pidx).and_then(|p| p.strokes.get_mut(idx)) {
                s.layer_id = lid;
            }
        }
        let sh_assigns = r.read_varu32()? as usize;
        for _ in 0..sh_assigns {
            let pidx = r.read_varu32()? as usize;
            let idx = r.read_varu32()? as usize;
            let lid = r.read_varu32()?;
            if let Some(sh) = pages.get_mut(pidx).and_then(|p| p.shapes.get_mut(idx)) {
                sh.layer_id = lid;
            }
        }
        let f_assigns = r.read_varu32()? as usize;
        for _ in 0..f_assigns {
            let pidx = r.read_varu32()? as usize;
            let idx = r.read_varu32()? as usize;
            let lid = r.read_varu32()?;
            if let Some(f) = pages.get_mut(pidx).and_then(|p| p.fields.get_mut(idx)) {
                f.layer_id = lid;
            }
        }
        let im_assigns = r.read_varu32()? as usize;
        for _ in 0..im_assigns {
            let pidx = r.read_varu32()? as usize;
            let idx = r.read_varu32()? as usize;
            let lid = r.read_varu32()?;
            if let Some(im) = pages
                .get_mut(pidx)
                .and_then(|p| p.placed_images.get_mut(idx))
            {
                im.layer_id = lid;
            }
        }
    }

    if version >= 5 && r.remaining() >= 4 && r.peek_bytes(4) == Some(b"IMG4") {
        let _ = r.read_bytes(4)?;
        let count = r.read_varu32()? as usize;
        for _ in 0..count {
            let pidx = r.read_varu32()? as usize;
            let idx = r.read_varu32()? as usize;
            let rot = r.read_f32()?;
            let op = r.read_f32()?.clamp(0.05, 1.0);
            let cuv = [r.read_f32()?, r.read_f32()?, r.read_f32()?, r.read_f32()?];
            if let Some(im) = pages
                .get_mut(pidx)
                .and_then(|p| p.placed_images.get_mut(idx))
            {
                im.rotation_deg = if rot.is_finite() { rot } else { 0.0 };
                im.opacity = if op.is_finite() { op.clamp(0.05, 1.0) } else { 1.0 };
                im.crop_uv = cuv;
                im.crop_uv = im.normalized_crop_uv();
            }
        }
    }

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
        layers,
        active_layer_id,
    })
}

fn encode_page(
    page: &PageState,
    w: &mut Vec<u8>,
    json_buf: &mut Vec<u8>,
) -> Result<(), SidecarError> {
    match page.kind {
        PageKind::Original { orig_page_index } => {
            w.push(0);
            write_varu32(w, orig_page_index as u32);
        }
        PageKind::BlankInserted { guide } => {
            w.push(1);
            w.push(guide.to_u8());
        }
    }
    write_f32(w, page.base_width);
    write_f32(w, page.base_height);
    write_f32(w, page.margins.top);
    write_f32(w, page.margins.right);
    write_f32(w, page.margins.bottom);
    write_f32(w, page.margins.left);

    let mut pflags = 0u8;
    if page.scanned {
        pflags |= 1 << 0;
    }
    if page.needs_invisible_ocr_layer {
        pflags |= 1 << 1;
    }
    if page.is_dynamic_note {
        pflags |= 1 << 2;
    }
    w.push(pflags);

    // OCR words
    write_varu32(w, page.ocr_words.len() as u32);
    for ow in &page.ocr_words {
        write_str(w, &ow.text);
        write_rect(w, ow.rect);
        write_f32(w, ow.confidence);
        match ow.font_size {
            Some(sz) => {
                w.push(1);
                write_f32(w, sz);
            }
            None => w.push(0),
        }
        write_opt_str(w, ow.font_name.as_deref());
    }

    // Fillable Fields
    write_varu32(w, page.fields.len() as u32);
    for f in &page.fields {
        write_str(w, &f.id.0);
        write_varu32(w, f.page_index as u32);
        write_rect(w, f.rect);
        w.push(f.field_type.to_u8());
        write_str(w, &f.value);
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
        w.push(fflags);
        w.push(f.source.to_u8());
        write_opt_str(w, f.label.as_deref());
        write_opt_str(w, f.prompt.as_deref());
        match &f.font_hint {
            Some(fh) => {
                w.push(1);
                w.push(fh.family.to_u8());
                write_f32(w, fh.size_pt);
                write_opt_str(w, fh.pdf_font_name.as_deref());
            }
            None => w.push(0),
        }
    }

    // Delta-packed Vector Strokes (Spec §4: delta/packed [x, y, pressure, tilt])
    write_varu32(w, page.strokes.len() as u32);
    for s in &page.strokes {
        encode_stroke(s, w);
    }

    // Shapes (compact JSON per shape for flexible structured diagram primitives)
    write_varu32(w, page.shapes.len() as u32);
    for sh in &page.shapes {
        json_buf.clear();
        serde_json::to_writer(&mut *json_buf, sh)
            .map_err(|e| SidecarError::Corrupted(format!("shape json encode failed: {e}")))?;
        write_varu32(w, json_buf.len() as u32);
        w.extend_from_slice(json_buf);
    }

    // Format v2: margin_guide + detected_images
    w.push(page.margin_guide.to_u8());
    write_varu32(w, page.detected_images.len() as u32);
    for img in &page.detected_images {
        write_str(w, &img.id);
        write_varu32(w, img.page_index as u32);
        write_rect(w, img.rect);
        write_varu32(w, img.pixel_width);
        write_varu32(w, img.pixel_height);
        write_opt_str(w, img.caption.as_deref());
        w.push(if img.is_full_page_scan { 1 } else { 0 });
    }

    // Format v3: single-page rotation, placed snippet images, and per-field handwritten stroke sources
    write_varu32(w, page.rotation_deg as u32);
    write_varu32(w, page.placed_images.len() as u32);
    for pi in &page.placed_images {
        write_str(w, &pi.id);
        write_rect(w, pi.rect);
        write_varu32(w, pi.width_px);
        write_varu32(w, pi.height_px);
        write_varu32(w, pi.png_bytes.len() as u32);
        w.extend_from_slice(&pi.png_bytes);
    }

    let hw_count = page
        .fields
        .iter()
        .filter(|f| f.handwritten_source.is_some())
        .count();
    write_varu32(w, hw_count as u32);
    if hw_count > 0 {
        for (fidx, f) in page.fields.iter().enumerate() {
            if let Some(strokes) = f.handwritten_source.as_deref() {
                write_varu32(w, fidx as u32);
                write_varu32(w, strokes.len() as u32);
                for s in strokes {
                    encode_stroke(s, w);
                }
            }
        }
    }

    // Format v5: rich text formatting attributes (FontHint extras + per-range TextStyleSpans)
    // plus optional backwards-compatible 3rd tuple element `Option<MathPlotSpec>` when `plot.is_some()`.
    let styled_count = page
        .fields
        .iter()
        .filter(|f| f.has_rich_formatting() || f.plot.is_some())
        .count();
    write_varu32(w, styled_count as u32);
    if styled_count > 0 {
        for (fidx, f) in page.fields.iter().enumerate() {
            if f.has_rich_formatting() || f.plot.is_some() {
                write_varu32(w, fidx as u32);
                json_buf.clear();
                if f.plot.is_some() {
                    serde_json::to_writer(&mut *json_buf, &(&f.font_hint, &f.style_spans, &f.plot))
                        .map_err(|e| {
                            SidecarError::Corrupted(format!("style+plot json encode failed: {e}"))
                        })?;
                } else {
                    serde_json::to_writer(&mut *json_buf, &(&f.font_hint, &f.style_spans))
                        .map_err(|e| {
                            SidecarError::Corrupted(format!("style json encode failed: {e}"))
                        })?;
                }
                write_varu32(w, json_buf.len() as u32);
                w.extend_from_slice(json_buf);
            }
        }
    }

    Ok(())
}

fn decode_page(r: &mut ByteReader<'_>, version: u16) -> Result<PageState, SidecarError> {
    let kind = match r.read_u8()? {
        0 => PageKind::Original {
            orig_page_index: r.read_varu32()? as usize,
        },
        1 => PageKind::BlankInserted {
            guide: PageGuide::from_u8(r.read_u8()?),
        },
        other => return Err(SidecarError::Corrupted(format!("bad page kind {other}"))),
    };
    let base_width = r.read_f32()?;
    let base_height = r.read_f32()?;
    let margins = MarginExpansion {
        top: r.read_f32()?,
        right: r.read_f32()?,
        bottom: r.read_f32()?,
        left: r.read_f32()?,
    };
    let pflags = r.read_u8()?;
    let scanned = (pflags & (1 << 0)) != 0;
    let needs_invisible_ocr_layer = (pflags & (1 << 1)) != 0;
    let is_dynamic_note = (pflags & (1 << 2)) != 0;

    let ow_count = r.read_varu32()? as usize;
    let mut ocr_words = Vec::with_capacity(ow_count.min(16384));
    for _ in 0..ow_count {
        let text = r.read_str()?;
        let rect = r.read_rect()?;
        let confidence = r.read_f32()?;
        let font_size = if r.read_u8()? != 0 {
            Some(r.read_f32()?)
        } else {
            None
        };
        let font_name = r.read_opt_str()?;
        ocr_words.push(OcrWord {
            text,
            rect,
            confidence,
            font_size,
            font_name,
        });
    }

    let f_count = r.read_varu32()? as usize;
    let mut fields = Vec::with_capacity(f_count.min(4096));
    for _ in 0..f_count {
        let id = FieldId(r.read_str()?);
        let page_index = r.read_varu32()? as usize;
        let rect = r.read_rect()?;
        let field_type = FieldType::from_u8(r.read_u8()?)
            .ok_or_else(|| SidecarError::Corrupted("invalid field_type".into()))?;
        let value = r.read_str()?;
        let fflags = r.read_u8()?;
        let source = FieldSource::from_u8(r.read_u8()?)
            .ok_or_else(|| SidecarError::Corrupted("invalid field_source".into()))?;
        let label = r.read_opt_str()?;
        let prompt = r.read_opt_str()?;
        let font_hint = if r.read_u8()? != 0 {
            let family = FontFamilyHint::from_u8(r.read_u8()?);
            let size_pt = r.read_f32()?;
            let pdf_font_name = r.read_opt_str()?;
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
            plot: None,
            layer_id: 0,
        });
    }

    let s_count = r.read_varu32()? as usize;
    let mut strokes = Vec::with_capacity(s_count.min(16384));
    for _ in 0..s_count {
        strokes.push(decode_stroke(r)?);
    }

    let sh_count = r.read_varu32()? as usize;
    let mut shapes = Vec::with_capacity(sh_count.min(4096));
    for _ in 0..sh_count {
        let len = r.read_varu32()? as usize;
        let slice = r.read_bytes(len)?;
        let sh: Shape = serde_json::from_slice(slice)
            .map_err(|e| SidecarError::Corrupted(format!("bad shape json: {e}")))?;
        shapes.push(sh);
    }

    let (margin_guide, detected_images) = if version >= 2 {
        let mg = PageGuide::from_u8(r.read_u8()?);
        let img_count = r.read_varu32()? as usize;
        let mut imgs = Vec::with_capacity(img_count.min(2048));
        for _ in 0..img_count {
            let id = r.read_str()?;
            let page_index = r.read_varu32()? as usize;
            let rect = r.read_rect()?;
            let pixel_width = r.read_varu32()?;
            let pixel_height = r.read_varu32()?;
            let caption = r.read_opt_str()?;
            let is_full_page_scan = r.read_u8()? != 0;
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
        let rot = (r.read_varu32()? as u16) % 360;
        let pi_count = r.read_varu32()? as usize;
        let mut pis = Vec::with_capacity(pi_count.min(256));
        for _ in 0..pi_count {
            let id = r.read_str()?;
            let rect = r.read_rect()?;
            let width_px = r.read_varu32()?;
            let height_px = r.read_varu32()?;
            let len = r.read_varu32()? as usize;
            let png_bytes = r.read_bytes(len)?.to_vec();
            pis.push(PlacedImage::new(
                id,
                rect,
                width_px,
                height_px,
                png_bytes,
                0,
            ));
        }
        let hw_count = r.read_varu32()? as usize;
        for _ in 0..hw_count {
            let fidx = r.read_varu32()? as usize;
            let sc = r.read_varu32()? as usize;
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
        let styled_count = r.read_varu32()? as usize;
        for _ in 0..styled_count {
            let fidx = r.read_varu32()? as usize;
            let len = r.read_varu32()? as usize;
            let slice = r.read_bytes(len)?;
            if let Ok((fh, spans, plot)) = serde_json::from_slice::<(
                Option<FontHint>,
                Vec<TextStyleSpan>,
                Option<MathPlotSpec>,
            )>(slice)
            {
                if let Some(f) = fields.get_mut(fidx) {
                    if fh.is_some() {
                        f.font_hint = fh;
                    }
                    f.style_spans = spans;
                    f.plot = plot;
                }
            } else if let Ok((fh, spans)) =
                serde_json::from_slice::<(Option<FontHint>, Vec<TextStyleSpan>)>(slice)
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
        crop: PageCrop::ZERO,
        margin_guide,
        rotation_deg,
        is_dynamic_note,
        note_min_height: if is_dynamic_note {
            base_height.min(54.0)
        } else {
            0.0
        },
        scanned,
        needs_invisible_ocr_layer,
        ocr_words,
        fields,
        detected_images,
        placed_images,
        links: Vec::new(),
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

fn encode_stroke(s: &Stroke, w: &mut Vec<u8>) {
    w.extend_from_slice(&s.id.to_le_bytes());
    write_varu32(w, s.page_index as u32);
    // Backwards-compatible bit packing: bits 0..2 = StrokeTool, bits 2..4 = StrokeStyle (0 = Solid).
    let tool_and_style = (s.tool.to_u8() & 0x03) | ((s.style.to_u8() & 0x03) << 2);
    w.push(tool_and_style);
    w.extend_from_slice(&s.color);
    write_f32(w, s.base_width);
    write_varu32(w, s.points.len() as u32);

    w.reserve(s.points.len() * 6);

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

        write_vari32(w, qx - prev_x);
        write_vari32(w, qy - prev_y);
        write_vari32(w, qp - prev_p);
        write_vari32(w, qtx - prev_tx);
        write_vari32(w, qty - prev_ty);

        prev_x = qx;
        prev_y = qy;
        prev_p = qp;
        prev_tx = qtx;
        prev_ty = qty;
    }
}

fn decode_stroke(r: &mut ByteReader<'_>) -> Result<Stroke, SidecarError> {
    let id = u64::from_le_bytes(r.read_array::<8>()?);
    let page_index = r.read_varu32()? as usize;
    let tool_and_style = r.read_u8()?;
    let tool = StrokeTool::from_u8(tool_and_style & 0x03)
        .ok_or_else(|| SidecarError::Corrupted("invalid stroke tool".into()))?;
    let style = StrokeStyle::from_u8((tool_and_style >> 2) & 0x03);
    let color = r.read_array::<4>()?;
    let base_width = r.read_f32()?;
    let n = r.read_varu32()? as usize;

    let mut points = Vec::with_capacity(n.min(65536));
    let mut prev_x = 0_i32;
    let mut prev_y = 0_i32;
    let mut prev_p = 0_i32;
    let mut prev_tx = 0_i32;
    let mut prev_ty = 0_i32;

    for _ in 0..n {
        prev_x += r.read_vari32()?;
        prev_y += r.read_vari32()?;
        prev_p += r.read_vari32()?;
        prev_tx += r.read_vari32()?;
        prev_ty += r.read_vari32()?;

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
        style,
        color,
        base_width,
        points,
        layer_id: 0,
    })
}

struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline(always)]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline(always)]
    fn peek_bytes(&self, n: usize) -> Option<&'a [u8]> {
        self.buf.get(self.pos..self.pos.checked_add(n)?)
    }

    #[inline(always)]
    fn read_u8(&mut self) -> Result<u8, SidecarError> {
        if self.pos >= self.buf.len() {
            return Err(SidecarError::Corrupted("unexpected EOF".into()));
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }

    #[inline(always)]
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], SidecarError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| SidecarError::Corrupted("length overflow".into()))?;
        if end > self.buf.len() {
            return Err(SidecarError::Corrupted("unexpected EOF".into()));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline(always)]
    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], SidecarError> {
        let s = self.read_bytes(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(s);
        Ok(arr)
    }

    #[inline(always)]
    fn read_f32(&mut self) -> Result<f32, SidecarError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    #[inline(always)]
    fn read_rect(&mut self) -> Result<Rect, SidecarError> {
        let s = self.read_bytes(16)?;
        Ok(Rect::new(
            f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            f32::from_le_bytes([s[4], s[5], s[6], s[7]]),
            f32::from_le_bytes([s[8], s[9], s[10], s[11]]),
            f32::from_le_bytes([s[12], s[13], s[14], s[15]]),
        ))
    }

    #[inline(always)]
    fn read_varu32(&mut self) -> Result<u32, SidecarError> {
        let b0 = self.read_u8()?;
        if (b0 & 0x80) == 0 {
            return Ok(b0 as u32);
        }
        let mut result = (b0 & 0x7F) as u32;
        let mut shift = 7u32;
        for _ in 1..5 {
            let b = self.read_u8()?;
            result |= ((b & 0x7F) as u32) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(SidecarError::Corrupted("varu32 overflow".into()))
    }

    #[inline(always)]
    fn read_vari32(&mut self) -> Result<i32, SidecarError> {
        let zz = self.read_varu32()?;
        Ok(((zz >> 1) as i32) ^ (-((zz & 1) as i32)))
    }

    #[inline]
    fn read_str(&mut self) -> Result<String, SidecarError> {
        let len = self.read_varu32()? as usize;
        let bytes = self.read_bytes(len)?;
        let s = std::str::from_utf8(bytes)
            .map_err(|e| SidecarError::Corrupted(format!("invalid utf8: {e}")))?;
        Ok(s.to_owned())
    }

    #[inline]
    fn read_opt_str(&mut self) -> Result<Option<String>, SidecarError> {
        if self.read_u8()? != 0 {
            Ok(Some(self.read_str()?))
        } else {
            Ok(None)
        }
    }
}

#[inline(always)]
fn write_f32(w: &mut Vec<u8>, v: f32) {
    w.extend_from_slice(&v.to_le_bytes());
}

#[inline(always)]
fn write_rect(w: &mut Vec<u8>, rect: Rect) {
    let mut buf = [0u8; 16];
    buf[0..4].copy_from_slice(&rect.x.to_le_bytes());
    buf[4..8].copy_from_slice(&rect.y.to_le_bytes());
    buf[8..12].copy_from_slice(&rect.w.to_le_bytes());
    buf[12..16].copy_from_slice(&rect.h.to_le_bytes());
    w.extend_from_slice(&buf);
}

#[inline(always)]
fn write_varu32(w: &mut Vec<u8>, mut v: u32) {
    if v < 0x80 {
        w.push(v as u8);
        return;
    }
    let mut buf = [0u8; 5];
    let mut i = 0;
    while v >= 0x80 {
        buf[i] = ((v as u8) & 0x7F) | 0x80;
        v >>= 7;
        i += 1;
    }
    buf[i] = v as u8;
    w.extend_from_slice(&buf[..=i]);
}

#[inline(always)]
fn write_vari32(w: &mut Vec<u8>, v: i32) {
    let zz = ((v << 1) ^ (v >> 31)) as u32;
    write_varu32(w, zz);
}

#[inline(always)]
fn write_str(w: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    write_varu32(w, b.len() as u32);
    w.extend_from_slice(b);
}

#[inline(always)]
fn write_opt_str(w: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            w.push(1);
            write_str(w, v);
        }
        None => w.push(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn sidecar_v5_loads_legacy_pre_ext3_payload_and_roundtrips_ext3() {
        let mut doc = Document::new(
            PathBuf::from("legacy.pdf"),
            PathBuf::from(".covalence/legacy.orig.pdf"),
            PathBuf::from(".covalence/legacy.covalence"),
            vec![PageState::new_original(0, 595.0, 842.0)],
            [7u8; 32],
        );
        doc.pages[0].crop = PageCrop {
            top: 12.0,
            right: 45.0,
            bottom: 18.0,
            left: 22.0,
        };
        let lid = doc.add_layer("Notes".to_string());
        doc.toggle_layer_locked(lid);

        let mut payload = Vec::new();
        encode_payload(&doc, &mut payload).unwrap();

        // Full EXT3 v5 round-trip
        let mut r_full = ByteReader::new(&payload);
        let decoded_full = decode_payload(&mut r_full, FORMAT_VERSION).unwrap();
        assert!((decoded_full.pages[0].crop.right - 45.0).abs() < 0.01);
        assert_eq!(decoded_full.layers.len(), 2);
        assert_eq!(decoded_full.active_layer_id, lid);

        // Simulate an older v5 sidecar written BEFORE Phase 3 (no `EXT3` tail block!)
        let ext3_pos = payload
            .windows(4)
            .rposition(|w| w == b"EXT3")
            .expect("EXT3 trailer present");
        let legacy_payload = &payload[..ext3_pos];
        let mut r_legacy = ByteReader::new(legacy_payload);
        let decoded_legacy = decode_payload(&mut r_legacy, FORMAT_VERSION).unwrap();
        assert_eq!(decoded_legacy.pages[0].crop, PageCrop::ZERO);
        assert_eq!(decoded_legacy.layers.len(), 1);
        assert_eq!(decoded_legacy.layers[0].id, 0);
        assert!(decoded_legacy.layers[0].visible);
        assert!(!decoded_legacy.layers[0].locked);
        assert!(decoded_legacy.layers[0].export);
        assert_eq!(decoded_legacy.active_layer_id, 0);
    }
}
