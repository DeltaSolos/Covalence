use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_float, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;

use crate::model::{PdfLink, PdfLinkTarget, Rect};

pub type PdfError = String;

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
    font_id: u16,
    _pad: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfFontName {
    name: [c_char; 64],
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

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CovPdfLinkObj {
    left: c_float,
    top: c_float,
    right: c_float,
    bottom: c_float,
    target_page: c_int,
    target_y: c_float,
    uri: [c_char; 512],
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
    fn cov_pdfium_get_all_page_sizes(
        doc: *mut c_void,
        out_wh: *mut c_float,
        count: c_int,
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
        out_fonts: *mut *mut CovPdfFontName,
        out_font_count: *mut c_int,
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
    fn cov_pdfium_extract_links(
        doc: *mut c_void,
        page_index: c_int,
        out_links: *mut *mut CovPdfLinkObj,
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
    ExtractLinks {
        doc_id: u64,
        page_index: usize,
        reply: mpsc::Sender<Vec<PdfLink>>,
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
                // Strictly single-threaded priority scheduling: interactive Open/RenderTile/Outline/Close
                // always drain ahead of background ExtractDigital requests.
                let mut hi_queue: VecDeque<GlobalPdfCmd> = VecDeque::new();
                let mut lo_queue: VecDeque<GlobalPdfCmd> = VecDeque::new();

                loop {
                    while let Ok(cmd) = rx.try_recv() {
                        match cmd {
                            GlobalPdfCmd::ExtractDigital { .. } => lo_queue.push_back(cmd),
                            other => hi_queue.push_back(other),
                        }
                    }

                    let cmd = if let Some(cmd) = hi_queue.pop_front() {
                        cmd
                    } else if let Some(cmd) = lo_queue.pop_front() {
                        cmd
                    } else {
                        match rx.recv() {
                            Ok(cmd) => {
                                if matches!(cmd, GlobalPdfCmd::ExtractDigital { .. }) {
                                    lo_queue.push_back(cmd);
                                    continue;
                                }
                                cmd
                            }
                            Err(_) => break,
                        }
                    };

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
                            if count > 0 && count <= 32 {
                                let mut stack_wh = [0.0_f32; 64];
                                unsafe {
                                    cov_pdfium_get_all_page_sizes(
                                        doc,
                                        stack_wh.as_mut_ptr(),
                                        count as c_int,
                                    );
                                }
                                for pair in stack_wh[..count * 2].chunks_exact(2) {
                                    sizes.push((pair[0], pair[1]));
                                }
                            } else if count > 32 {
                                let mut raw_wh = vec![0.0_f32; count * 2];
                                unsafe {
                                    cov_pdfium_get_all_page_sizes(
                                        doc,
                                        raw_wh.as_mut_ptr(),
                                        count as c_int,
                                    );
                                }
                                for pair in raw_wh.chunks_exact(2) {
                                    sizes.push((pair[0], pair[1]));
                                }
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
                            let Some(byte_len) = (width_px as usize)
                                .checked_mul(height_px as usize)
                                .and_then(|n| n.checked_mul(4))
                            else {
                                let _ = reply.send(Err("PDFium tile dimensions overflow".into()));
                                continue;
                            };
                            // Avoid eager 255-fill or zero-fill before C bridge fills white and renders directly in-place.
                            let mut rgba: Vec<u8> = Vec::with_capacity(byte_len);
                            let ok = if byte_len > 0 {
                                unsafe {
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
                                }
                            } else {
                                0
                            };
                            if ok != 0 {
                                // SAFETY: cov_pdfium_render_tile unconditionally initializes all byte_len bytes before returning non-zero.
                                unsafe {
                                    rgba.set_len(byte_len);
                                }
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
                        GlobalPdfCmd::ExtractLinks {
                            doc_id,
                            page_index,
                            reply,
                        } => {
                            let mut out = Vec::new();
                            if let Some(&doc) = docs.get(&doc_id) {
                                unsafe {
                                    let mut ptr: *mut CovPdfLinkObj = std::ptr::null_mut();
                                    let mut cnt: c_int = 0;
                                    if cov_pdfium_extract_links(
                                        doc,
                                        page_index as c_int,
                                        &mut ptr,
                                        &mut cnt,
                                    ) != 0
                                        && !ptr.is_null()
                                        && cnt > 0
                                    {
                                        let slice = std::slice::from_raw_parts(ptr, cnt as usize);
                                        out.reserve(slice.len());
                                        for item in slice {
                                            let rect = Rect::from_ltrb(
                                                item.left,
                                                item.top,
                                                item.right,
                                                item.bottom,
                                            );
                                            if item.target_page >= 0 {
                                                out.push(PdfLink {
                                                    rect,
                                                    target: PdfLinkTarget::InternalPage {
                                                        page_index: item.target_page as usize,
                                                        y_pt: (item.target_y >= 0.0)
                                                            .then_some(item.target_y),
                                                    },
                                                });
                                            } else {
                                                let uri = CStr::from_ptr(item.uri.as_ptr())
                                                    .to_string_lossy()
                                                    .into_owned();
                                                if !uri.trim().is_empty() {
                                                    out.push(PdfLink {
                                                        rect,
                                                        target: PdfLinkTarget::ExternalUri(uri),
                                                    });
                                                }
                                            }
                                        }
                                        cov_pdfium_free(ptr as *mut c_void);
                                    } else if !ptr.is_null() {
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
    fn extract_links(&self, _orig_page_index: usize) -> Vec<PdfLink> {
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

    /// Batched accessor for all page `(width_pt, height_pt)` dimensions.
    pub fn page_sizes_all(&self) -> Result<Vec<(f32, f32)>, PdfError> {
        Ok(self.page_sizes.clone())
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
    let mut fonts_ptr: *mut CovPdfFontName = std::ptr::null_mut();
    let mut font_count: c_int = 0;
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
        &mut fonts_ptr,
        &mut font_count,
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

    let mut font_table: Vec<String> = Vec::new();
    if !fonts_ptr.is_null() && font_count > 0 {
        let fslice = std::slice::from_raw_parts(fonts_ptr, font_count as usize);
        font_table.reserve(fslice.len());
        for f in fslice {
            font_table.push(
                CStr::from_ptr(f.name.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        cov_pdfium_free(fonts_ptr as *mut c_void);
    } else if !fonts_ptr.is_null() {
        cov_pdfium_free(fonts_ptr as *mut c_void);
    }

    if !chars_ptr.is_null() && char_count > 0 {
        let slice = std::slice::from_raw_parts(chars_ptr, char_count as usize);
        out.chars.reserve(slice.len());
        for c in slice {
            if let Some(ch) = char::from_u32(c.unicode) {
                let fname = if c.font_id > 0 {
                    font_table
                        .get((c.font_id - 1) as usize)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                out.chars.push(DigitalChar {
                    rect: Rect::from_ltrb(c.left, c.top, c.right, c.bottom),
                    ch,
                    font_size: c.font_size,
                    font_name: fname,
                });
            }
        }
        cov_pdfium_free(chars_ptr as *mut c_void);
    } else if !chars_ptr.is_null() {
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
    } else if !annots_ptr.is_null() {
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
    } else if !images_ptr.is_null() {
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

    fn extract_links(&self, orig_page_index: usize) -> Vec<PdfLink> {
        let (reply_tx, reply_rx) = mpsc::channel();
        if global_pdfium_tx()
            .send(GlobalPdfCmd::ExtractLinks {
                doc_id: self.doc_id,
                page_index: orig_page_index,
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
    /// Quantized DPI bucket (`96`, `144`, `216`, `312`, `384`).
    pub dpi_bucket: u16,
}

struct TileEntry {
    img: Arc<RenderedImage>,
    last_used: u64,
}

/// Memory-bounded LRU cache for rendered PDF page bitmaps (Arc-shared for zero-copy 120+ FPS compositing).
pub struct TileCache {
    max_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<TileKey, TileEntry>,
}

impl TileCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(4 * 1024 * 1024),
            used_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    /// Quantizes arbitrary target DPI into 5 coarse buckets (`96, 144, 216, 312, 384`)
    /// to minimize re-rasterizations and RAM churn during interactive zooming.
    pub fn quantize_dpi(dpi: f32) -> u16 {
        if dpi <= 120.0 {
            96
        } else if dpi <= 180.0 {
            144
        } else if dpi <= 264.0 {
            216
        } else if dpi <= 348.0 {
            312
        } else {
            384
        }
    }

    pub fn get(&mut self, key: TileKey) -> Option<Arc<RenderedImage>> {
        if let Some(entry) = self.entries.get_mut(&key) {
            self.tick = self.tick.wrapping_add(1);
            entry.last_used = self.tick;
            Some(Arc::clone(&entry.img))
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
            self.used_bytes = self.used_bytes.saturating_sub(old.img.rgba.len());
        }

        // Prevent any single page from hoarding more than one superseded fallback DPI tile
        // when zooming across multiple DPI buckets.
        let mut same_page_count = 0usize;
        for k in self.entries.keys() {
            if k.orig_page_index == key.orig_page_index {
                same_page_count += 1;
            }
        }
        while same_page_count > 1 {
            let oldest_same = self
                .entries
                .iter()
                .filter(|(k, _)| k.orig_page_index == key.orig_page_index)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(&k, _)| k);
            if let Some(evict_key) = oldest_same {
                if let Some(evicted) = self.entries.remove(&evict_key) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted.img.rgba.len());
                }
                same_page_count -= 1;
            } else {
                break;
            }
        }

        // Under cache pressure, evict superseded DPI entries for the same page first
        // before evicting tiles belonging to other pages.
        while self.used_bytes + sz > self.max_bytes {
            let same_page_victim = self
                .entries
                .iter()
                .filter(|(k, _)| k.orig_page_index == key.orig_page_index)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(&k, _)| k);
            let victim = same_page_victim.or_else(|| {
                self.entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(&k, _)| k)
            });
            if let Some(evict_key) = victim {
                if let Some(evicted) = self.entries.remove(&evict_key) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted.img.rgba.len());
                }
            } else {
                break;
            }
        }

        let arc = Arc::new(img);
        self.used_bytes += sz;
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(
            key,
            TileEntry {
                img: Arc::clone(&arc),
                last_used: self.tick,
            },
        );
        arc
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.used_bytes = 0;
        self.tick = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_minimal_rgb_pdf(path: &Path, page_count: usize) {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = vec![0usize];
        let mut push_obj = |body: &[u8], buf: &mut Vec<u8>| -> usize {
            offsets.push(buf.len());
            let id = offsets.len() - 1;
            let _ = write!(buf, "{} 0 obj\n", id);
            buf.extend_from_slice(body);
            buf.extend_from_slice(b"\nendobj\n");
            id
        };

        // 1: Catalog, 2: Pages, 3: Font
        push_obj(b"<< /Type /Catalog /Pages 2 0 R >>", &mut pdf);
        let mut kids = String::new();
        for i in 0..page_count {
            let page_id = 4 + i * 2;
            kids.push_str(&format!("{} 0 R ", page_id));
        }
        let pages_body = format!(
            "<< /Type /Pages /Kids [ {}] /Count {} >>",
            kids, page_count
        );
        push_obj(pages_body.as_bytes(), &mut pdf);
        push_obj(
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            &mut pdf,
        );

        // Draw pure Red, Green, Blue bands + text on each page
        for i in 0..page_count {
            let content_id = 5 + i * 2;
            let page_body = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                content_id
            );
            push_obj(page_body.as_bytes(), &mut pdf);
            let stream = format!(
                "1 0 0 rg 10 120 50 60 re f\n\
                 0 1 0 rg 70 120 50 60 re f\n\
                 0 0 1 rg 130 120 50 60 re f\n\
                 0 0 0 rg BT /F1 12 Tf 1 0 0 1 20 40 Tm (Page {}) Tj ET\n",
                i + 1
            );
            let content_body = format!(
                "<< /Length {} >>\nstream\n{}endstream",
                stream.len(),
                stream
            );
            push_obj(content_body.as_bytes(), &mut pdf);
        }

        let xref_pos = pdf.len();
        let _ = write!(pdf, "xref\n0 {}\n0000000000 65535 f \n", offsets.len());
        for &off in &offsets[1..] {
            let _ = write!(pdf, "{:010} 00000 n \n", off);
        }
        let _ = write!(
            pdf,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            offsets.len(),
            xref_pos
        );
        std::fs::write(path, pdf).expect("write test pdf");
    }

    #[test]
    fn zero_copy_render_preserves_rgb_channels_and_alpha_and_page_cache_lru() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rgb_6pages.pdf");
        write_minimal_rgb_pdf(&path, 6);

        let engine = PdfiumEngine::open(&path).expect("open pdf");
        assert_eq!(engine.page_count(), 6);
        let sizes = engine.page_sizes_all().expect("page_sizes_all");
        assert_eq!(sizes.len(), 6);
        assert_eq!(sizes[0], (200.0, 200.0));

        // Render page 0 at 72 DPI (1 pt == 1 px) and verify R, G, B, A channels are exact
        let img = engine.render_page(0, 72.0).expect("render page 0");
        assert_eq!((img.width, img.height), (200, 200));
        let px = |x: u32, y: u32| -> [u8; 4] {
            let idx = ((y * img.width + x) * 4) as usize;
            [
                img.rgba[idx],
                img.rgba[idx + 1],
                img.rgba[idx + 2],
                img.rgba[idx + 3],
            ]
        };
        // PDF y in [120..180] -> top-down y in [20..80]; sample y = 50
        let red = px(35, 50);
        let green = px(95, 50);
        let blue = px(155, 50);
        let white = px(5, 5);
        assert!(red[0] > 230 && red[1] < 25 && red[2] < 25 && red[3] == 255, "red={:?}", red);
        assert!(green[0] < 25 && green[1] > 230 && green[2] < 25 && green[3] == 255, "green={:?}", green);
        assert!(blue[0] < 25 && blue[1] < 25 && blue[2] > 230 && blue[3] == 255, "blue={:?}", blue);
        assert_eq!(white, [255, 255, 255, 255], "white={:?}", white);

        // Exercise >4 pages to verify 4-slot FPDF_PAGE LRU eviction & interned font extraction
        for p in 0..6 {
            let r = engine.render_page(p, 72.0).expect("render page");
            assert_eq!(r.rgba.len(), 200 * 200 * 4);
            let dig = engine.extract_digital(p).expect("extract digital");
            let text: String = dig.chars.iter().map(|c| c.ch).collect();
            assert!(text.contains(&format!("Page {}", p + 1)), "text={:?}", text);
            assert!(
                dig.chars.iter().any(|c| c.font_name.contains("Helvetica")),
                "expected interned Helvetica font name"
            );
        }
    }

    #[test]
    fn tile_cache_quantize_buckets_and_superseded_dpi_eviction() {
        assert_eq!(TileCache::quantize_dpi(72.0), 96);
        assert_eq!(TileCache::quantize_dpi(120.0), 96);
        assert_eq!(TileCache::quantize_dpi(144.0), 144);
        assert_eq!(TileCache::quantize_dpi(216.0), 216);
        assert_eq!(TileCache::quantize_dpi(288.0), 312);
        assert_eq!(TileCache::quantize_dpi(384.0), 384);
        assert_eq!(TileCache::quantize_dpi(500.0), 384);

        let dummy = |bytes: usize, dpi: f32| RenderedImage {
            width: 1,
            height: 1,
            dpi,
            rgba: vec![0u8; bytes],
        };
        let mut cache = TileCache::new(4 * 1024 * 1024);
        let k_p0_96 = TileKey { orig_page_index: 0, dpi_bucket: 96 };
        let k_p1_96 = TileKey { orig_page_index: 1, dpi_bucket: 96 };
        let k_p0_216 = TileKey { orig_page_index: 0, dpi_bucket: 216 };

        cache.insert(k_p0_96, dummy(2 * 1024 * 1024, 96.0));
        cache.insert(k_p1_96, dummy(2 * 1024 * 1024, 96.0));
        // Touch p0_96 so p1_96 is older globally; inserting p0_216 under pressure
        // must evict superseded p0_96 first so p1_96 survives!
        assert!(cache.get(k_p0_96).is_some());
        cache.insert(k_p0_216, dummy(2 * 1024 * 1024, 216.0));
        assert!(cache.get(k_p0_96).is_none());
        assert!(cache.get(k_p1_96).is_some());
        assert!(cache.get(k_p0_216).is_some());
    }
}
