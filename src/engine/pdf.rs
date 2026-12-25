use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_float, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;

use crate::model::Rect;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfPathObj {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
    segment_count: c_int,
    has_stroke: c_int,
    has_fill: c_int,
    is_light_fill: c_int,
    line_width: c_float,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfLineSeg {
    x1: c_float,
    y1: c_float,
    x2: c_float,
    y2: c_float,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfCharObj {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
    font_size: c_float,
    unicode: u32,
    font_name: [c_char; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfAnnotObj {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
    subtype: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfImageObj {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
    pixel_w: c_int,
    pixel_h: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfOutlineItem {
    page_index: c_int,
    depth: c_int,
    title: [c_char; 128],
}

/// One entry in a PDF document's native Table of Contents / Outline bookmark tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineEntry {
    pub title: String,
    pub page_index: usize,
    pub depth: usize,
}

extern "C" {
    fn cov_pdfium_init();
    fn cov_pdfium_load_document(path: *const c_char) -> *mut c_void;
    fn cov_pdfium_close_document(doc: *mut c_void);
    fn cov_pdfium_get_page_count(doc: *mut c_void) -> c_int;
    fn cov_pdfium_get_page_size(
        doc: *mut c_void,
        page_index: c_int,
        width: *mut c_double,
        height: *mut c_double,
    ) -> c_int;
    fn cov_pdfium_render_tile(
        doc: *mut c_void,
        page_index: c_int,
        width_px: c_int,
        height_px: c_int,
        scale: c_float,
        offset_x: c_float,
        offset_y: c_float,
        out_rgba: *mut u8,
    ) -> c_int;
    fn cov_pdfium_extract_digital(
        doc: *mut c_void,
        page_index: c_int,
        out_paths: *mut *mut CovPdfPathObj,
        out_path_count: *mut c_int,
        out_segs: *mut *mut CovPdfLineSeg,
        out_seg_count: *mut c_int,
        out_chars: *mut *mut CovPdfCharObj,
        out_char_count: *mut c_int,
        out_annots: *mut *mut CovPdfAnnotObj,
        out_annot_count: *mut c_int,
        out_images: *mut *mut CovPdfImageObj,
        out_image_count: *mut c_int,
        out_has_large_image: *mut c_int,
    ) -> c_int;
    fn cov_pdfium_extract_outline(
        doc: *mut c_void,
        out_items: *mut *mut CovPdfOutlineItem,
        out_count: *mut c_int,
    ) -> c_int;
    fn cov_pdfium_free(ptr: *mut c_void);
}

enum GlobalPdfCmd {
    Open {
        c_path: CString,
        reply: mpsc::Sender<Result<(u64, Vec<(f32, f32)>), String>>,
    },
    RenderTile {
        doc_id: u64,
        page_index: usize,
        width_px: u32,
        height_px: u32,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
        dpi: f32,
        reply: mpsc::Sender<Result<RenderedImage, String>>,
    },
    ExtractDigital {
        doc_id: u64,
        page_index: usize,
        reply: mpsc::Sender<Result<DigitalPageObjects, String>>,
    },
    ExtractOutline {
        doc_id: u64,
        reply: mpsc::Sender<Vec<OutlineEntry>>,
    },
    Close {
        doc_id: u64,
    },
}

static PDFIUM_WORKER: OnceLock<mpsc::Sender<GlobalPdfCmd>> = OnceLock::new();

fn global_pdfium_tx() -> &'static mpsc::Sender<GlobalPdfCmd> {
    PDFIUM_WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<GlobalPdfCmd>();
        thread::Builder::new()
            .name("covalence-pdfium".to_string())
            .spawn(move || {
                unsafe {
                    cov_pdfium_init();
                }
                let mut docs: HashMap<u64, *mut c_void> = HashMap::new();
                let mut next_doc_id: u64 = 1;

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        GlobalPdfCmd::Open { c_path, reply } => {
                            let doc = unsafe { cov_pdfium_load_document(c_path.as_ptr()) };
                            if doc.is_null() {
                                let _ = reply.send(Err(
                                    "PDFium failed to load PDF document".to_string(),
                                ));
                                continue;
                            }
                            let count = unsafe { cov_pdfium_get_page_count(doc) }.max(0) as usize;
                            let mut sizes = Vec::with_capacity(count);
                            for i in 0..count {
                                let mut w: c_double = 595.0;
                                let mut h: c_double = 842.0;
                                unsafe {
                                    cov_pdfium_get_page_size(doc, i as c_int, &mut w, &mut h);
                                }
                                sizes.push((w as f32, h as f32));
                            }
                            let id = next_doc_id;
                            next_doc_id += 1;
                            docs.insert(id, doc);
                            let _ = reply.send(Ok((id, sizes)));
                        }
                        GlobalPdfCmd::RenderTile {
                            doc_id,
                            page_index,
                            width_px,
                            height_px,
                            scale,
                            offset_x,
                            offset_y,
                            dpi,
                            reply,
                        } => {
                            let Some(&doc) = docs.get(&doc_id) else {
                                let _ = reply.send(Err("PDFium document handle closed".into()));
                                continue;
                            };
                            let mut rgba =
                                vec![255u8; (width_px as usize) * (height_px as usize) * 4];
                            let ok = unsafe {
                                cov_pdfium_render_tile(
                                    doc,
                                    page_index as c_int,
                                    width_px as c_int,
                                    height_px as c_int,
                                    scale,
                                    offset_x,
                                    offset_y,
                                    rgba.as_mut_ptr(),
                                )
                            };
                            if ok != 0 {
                                let _ = reply.send(Ok(RenderedImage {
                                    width: width_px,
                                    height: height_px,
                                    dpi,
                                    rgba,
                                }));
                            } else {
                                let _ = reply.send(Err(format!(
                                    "PDFium failed to render page {}",
                                    page_index
                                )));
                            }
                        }
                        GlobalPdfCmd::ExtractDigital {
                            doc_id,
                            page_index,
                            reply,
                        } => {
                            let Some(&doc) = docs.get(&doc_id) else {
                                let _ = reply.send(Err("PDFium document handle closed".into()));
                                continue;
                            };
                            let res = unsafe { extract_digital_raw(doc, page_index) };
                            let _ = reply.send(res);
                        }
                        GlobalPdfCmd::ExtractOutline { doc_id, reply } => {
                            let mut out = Vec::new();
                            if let Some(&doc) = docs.get(&doc_id) {
                                unsafe {
                                    let mut ptr: *mut CovPdfOutlineItem = std::ptr::null_mut();
                                    let mut cnt: c_int = 0;
                                    if cov_pdfium_extract_outline(doc, &mut ptr, &mut cnt) != 0
                                        && !ptr.is_null()
                                        && cnt > 0
                                    {
                                        let slice = std::slice::from_raw_parts(ptr, cnt as usize);
                                        for item in slice {
                                            if item.page_index >= 0 {
                                                let title = CStr::from_ptr(item.title.as_ptr())
                                                    .to_string_lossy()
                                                    .into_owned();
                                                if !title.trim().is_empty() {
                                                    out.push(OutlineEntry {
                                                        title,
                                                        page_index: item.page_index as usize,
                                                        depth: item.depth.max(0) as usize,
                                                    });
                                                }
                                            }
                                        }
                                        cov_pdfium_free(ptr as *mut c_void);
                                    }
                                }
                            }
                            let _ = reply.send(out);
                        }
                        GlobalPdfCmd::Close { doc_id } => {
                            if let Some(doc) = docs.remove(&doc_id) {
                                unsafe {
                                    cov_pdfium_close_document(doc);
                                }
                            }
                        }
                    }
                }
            })
            .expect("failed to spawn global pdfium worker");
        tx
    })
}

#[derive(Debug, Clone)]
pub struct RenderedImage {
    pub width: u32,
    pub height: u32,
    pub dpi: f32,
    /// Unpremultiplied RGBA8888 pixels.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct DigitalPath {
    pub rect: Rect,
    pub segment_count: i32,
    pub has_stroke: bool,
    pub has_fill: bool,
    pub is_light_fill: bool,
    pub line_width: f32,
}

#[derive(Debug, Clone)]
pub struct DigitalChar {
    pub rect: Rect,
    pub ch: char,
    pub font_size: f32,
    pub font_name: String,
}

#[derive(Debug, Clone)]
pub struct DigitalAnnot {
    pub rect: Rect,
    /// PDFium `FPDF_ANNOT_WIDGET == 20`.
    pub subtype: i32,
}

#[derive(Debug, Clone, Copy)]
pub struct DigitalLineSeg {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct DigitalImage {
    pub rect: Rect,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

#[derive(Debug, Clone, Default)]
pub struct DigitalPageObjects {
    pub paths: Vec<DigitalPath>,
    pub segments: Vec<DigitalLineSeg>,
    pub chars: Vec<DigitalChar>,
    pub annots: Vec<DigitalAnnot>,
    pub images: Vec<DigitalImage>,
    pub has_large_image: bool,
}

/// Internal PDF rendering & digital object inspection seam (ADR-0002).
pub trait PdfEngine: Send + Sync {
    fn page_count(&self) -> usize;
    fn page_size(&self, orig_page_index: usize) -> Option<(f32, f32)>;
    fn render_page(&self, orig_page_index: usize, dpi: f32) -> Result<RenderedImage, String>;
    fn render_tile(
        &self,
        orig_page_index: usize,
        width_px: u32,
        height_px: u32,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Result<RenderedImage, String>;
    fn extract_digital(&self, orig_page_index: usize) -> Result<DigitalPageObjects, String>;
    fn outline(&self) -> Vec<OutlineEntry> {
        Vec::new()
    }
}

/// Thread-safe PDFium backend strictly serialized on a single global worker thread (ADR-0002).
pub struct PdfiumEngine {
    doc_id: u64,
    page_sizes: Vec<(f32, f32)>,
    _path: PathBuf,
}

impl PdfiumEngine {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        let c_path = CString::new(path_buf.to_string_lossy().as_bytes())
            .map_err(|_| "PDF path contains interior NUL".to_string())?;

        let (reply_tx, reply_rx) = mpsc::channel();
        global_pdfium_tx()
            .send(GlobalPdfCmd::Open {
                c_path,
                reply: reply_tx,
            })
            .map_err(|_| "global pdfium worker closed".to_string())?;

        let (doc_id, page_sizes) = reply_rx
            .recv()
            .map_err(|_| "global pdfium worker dropped reply".to_string())??;

        Ok(Self {
            doc_id,
            page_sizes,
            _path: path_buf,
        })
    }
}

impl Drop for PdfiumEngine {
    fn drop(&mut self) {
        let _ = global_pdfium_tx().send(GlobalPdfCmd::Close {
            doc_id: self.doc_id,
        });
    }
}

unsafe fn extract_digital_raw(
    doc: *mut c_void,
    page_index: usize,
) -> Result<DigitalPageObjects, String> {
    let mut paths_ptr: *mut CovPdfPathObj = std::ptr::null_mut();
    let mut path_count: c_int = 0;
    let mut segs_ptr: *mut CovPdfLineSeg = std::ptr::null_mut();
    let mut seg_count: c_int = 0;
    let mut chars_ptr: *mut CovPdfCharObj = std::ptr::null_mut();
    let mut char_count: c_int = 0;
    let mut annots_ptr: *mut CovPdfAnnotObj = std::ptr::null_mut();
    let mut annot_count: c_int = 0;
    let mut images_ptr: *mut CovPdfImageObj = std::ptr::null_mut();
    let mut image_count: c_int = 0;
    let mut has_large_image: c_int = 0;

    let ok = cov_pdfium_extract_digital(
        doc,
        page_index as c_int,
        &mut paths_ptr,
        &mut path_count,
        &mut segs_ptr,
        &mut seg_count,
        &mut chars_ptr,
        &mut char_count,
        &mut annots_ptr,
        &mut annot_count,
        &mut images_ptr,
        &mut image_count,
        &mut has_large_image,
    );
    if ok == 0 {
        return Err(format!("PDFium failed to inspect page {}", page_index));
    }

    let mut out = DigitalPageObjects {
        has_large_image: has_large_image != 0,
        ..Default::default()
    };

    if !paths_ptr.is_null() && path_count > 0 {
        let slice = std::slice::from_raw_parts(paths_ptr, path_count as usize);
        out.paths.reserve(slice.len());
        for p in slice {
            out.paths.push(DigitalPath {
                rect: Rect::from_ltrb(p.left, p.top, p.right, p.bottom),
                segment_count: p.segment_count,
                has_stroke: p.has_stroke != 0,
                has_fill: p.has_fill != 0,
                is_light_fill: p.is_light_fill != 0,
                line_width: p.line_width,
            });
        }
        cov_pdfium_free(paths_ptr as *mut c_void);
    }

    if !segs_ptr.is_null() && seg_count > 0 {
        let slice = std::slice::from_raw_parts(segs_ptr, seg_count as usize);
        out.segments.reserve(slice.len());
        for s in slice {
            out.segments.push(DigitalLineSeg {
                x1: s.x1,
                y1: s.y1,
                x2: s.x2,
                y2: s.y2,
            });
        }
        cov_pdfium_free(segs_ptr as *mut c_void);
    }

    if !chars_ptr.is_null() && char_count > 0 {
        let slice = std::slice::from_raw_parts(chars_ptr, char_count as usize);
        out.chars.reserve(slice.len());
        for c in slice {
            if let Some(ch) = char::from_u32(c.unicode) {
                let fname = CStr::from_ptr(c.font_name.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                out.chars.push(DigitalChar {
                    rect: Rect::from_ltrb(c.left, c.top, c.right, c.bottom),
                    ch,
                    font_size: c.font_size,
                    font_name: fname,
                });
            }
        }
        cov_pdfium_free(chars_ptr as *mut c_void);
    }

    if !annots_ptr.is_null() && annot_count > 0 {
        let slice = std::slice::from_raw_parts(annots_ptr, annot_count as usize);
        out.annots.reserve(slice.len());
        for a in slice {
            out.annots.push(DigitalAnnot {
                rect: Rect::from_ltrb(a.left, a.top, a.right, a.bottom),
                subtype: a.subtype,
            });
        }
        cov_pdfium_free(annots_ptr as *mut c_void);
    }

    if !images_ptr.is_null() && image_count > 0 {
        let slice = std::slice::from_raw_parts(images_ptr, image_count as usize);
        out.images.reserve(slice.len());
        for img in slice {
            out.images.push(DigitalImage {
                rect: Rect::from_ltrb(img.left, img.top, img.right, img.bottom),
                pixel_width: img.pixel_w.max(0) as u32,
                pixel_height: img.pixel_h.max(0) as u32,
            });
        }
        cov_pdfium_free(images_ptr as *mut c_void);
    }

    Ok(out)
}

impl PdfEngine for PdfiumEngine {
    fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    fn page_size(&self, orig_page_index: usize) -> Option<(f32, f32)> {
        self.page_sizes.get(orig_page_index).copied()
    }

    fn render_page(&self, orig_page_index: usize, dpi: f32) -> Result<RenderedImage, String> {
        let (w_pt, h_pt) = self
            .page_size(orig_page_index)
            .ok_or_else(|| format!("page {} out of range", orig_page_index))?;
        let scale = dpi / 72.0;
        let width_px = ((w_pt * scale).round() as u32).max(1);
        let height_px = ((h_pt * scale).round() as u32).max(1);
        self.render_tile(orig_page_index, width_px, height_px, scale, 0.0, 0.0)
    }

    fn render_tile(
        &self,
        orig_page_index: usize,
        width_px: u32,
        height_px: u32,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Result<RenderedImage, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        global_pdfium_tx()
            .send(GlobalPdfCmd::RenderTile {
                doc_id: self.doc_id,
                page_index: orig_page_index,
                width_px,
                height_px,
                scale,
                offset_x,
                offset_y,
                dpi: scale * 72.0,
                reply: reply_tx,
            })
            .map_err(|_| "pdfium worker closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "pdfium worker dropped reply".to_string())?
    }

    fn extract_digital(&self, orig_page_index: usize) -> Result<DigitalPageObjects, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        global_pdfium_tx()
            .send(GlobalPdfCmd::ExtractDigital {
                doc_id: self.doc_id,
                page_index: orig_page_index,
                reply: reply_tx,
            })
            .map_err(|_| "pdfium worker closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "pdfium worker dropped reply".to_string())?
    }

    fn outline(&self) -> Vec<OutlineEntry> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if global_pdfium_tx()
            .send(GlobalPdfCmd::ExtractOutline {
                doc_id: self.doc_id,
                reply: reply_tx,
            })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub orig_page_index: usize,
    /// Quantized DPI bucket (e.g., 72, 108, 144, 216, 288).
    pub dpi_bucket: u16,
}

/// Memory-bounded LRU cache for rendered PDF page bitmaps (Arc-shared for zero-copy 120+ FPS compositing).
pub struct TileCache {
    max_bytes: usize,
    used_bytes: usize,
    entries: HashMap<TileKey, Arc<RenderedImage>>,
    order: VecDeque<TileKey>,
}

impl TileCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(4 * 1024 * 1024),
            used_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn quantize_dpi(dpi: f32) -> u16 {
        let clamped = dpi.clamp(96.0, 432.0);
        (((clamped / 24.0).round() as u16) * 24).clamp(96, 432)
    }

    pub fn get(&mut self, key: TileKey) -> Option<Arc<RenderedImage>> {
        if self.entries.contains_key(&key) {
            self.order.retain(|k| k != &key);
            self.order.push_back(key);
            self.entries.get(&key).cloned()
        } else {
            None
        }
    }

    /// Returns the exact cached tile if present, otherwise the closest available cached DPI tile
    /// for `orig_page_index` (preferring higher DPI when available) so interactive zooming NEVER
    /// stalls the UI thread waiting on synchronous PDFium re-rasterization.
    pub fn get_best_available(
        &mut self,
        orig_page_index: usize,
        target_dpi: u16,
    ) -> Option<(u16, Arc<RenderedImage>)> {
        let exact = TileKey {
            orig_page_index,
            dpi_bucket: target_dpi,
        };
        if let Some(arc) = self.get(exact) {
            return Some((target_dpi, arc));
        }
        let best_key = self
            .entries
            .keys()
            .filter(|k| k.orig_page_index == orig_page_index)
            .copied()
            .min_by_key(|k| {
                let diff = (k.dpi_bucket as i32 - target_dpi as i32).abs();
                let prefer_hi = if k.dpi_bucket >= target_dpi { 0 } else { 1 };
                (diff, prefer_hi)
            })?;
        self.get(best_key).map(|arc| (best_key.dpi_bucket, arc))
    }

    pub fn insert(&mut self, key: TileKey, img: RenderedImage) -> Arc<RenderedImage> {
        let sz = img.rgba.len();
        if let Some(old) = self.entries.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.rgba.len());
            self.order.retain(|k| k != &key);
        }
        while self.used_bytes + sz > self.max_bytes {
            if let Some(evict_key) = self.order.pop_front() {
                if let Some(evicted) = self.entries.remove(&evict_key) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted.rgba.len());
                }
            } else {
                break;
            }
        }
        let arc = Arc::new(img);
        self.used_bytes += sz;
        self.order.push_back(key);
        self.entries.insert(key, Arc::clone(&arc));
        arc
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }
}
