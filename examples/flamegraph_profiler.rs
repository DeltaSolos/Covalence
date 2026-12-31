//! Comprehensive native Rust CPU + Heap RAM Profiler & Interactive SVG Flamegraph Generator
//! for all Covalence subsystems.
//!
//! Run with:
//!   nix develop path:. --command cargo run --release --example flamegraph_profiler -- baseline
//!   nix develop path:. --command cargo run --release --example flamegraph_profiler -- after

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use covalence::app::config::AppConfig;
use covalence::app::vim::AppController;
use covalence::engine::grammar::{check_text, CheckLanguage};
use covalence::engine::ink_convert::convert_strokes_to_field;
use covalence::engine::ocr::{HybridOcrBackend, OcrBackend};
use covalence::engine::pdf::{PdfEngine, PdfiumEngine, TileCache};
use covalence::mcp::tools::execute_tool_on_doc;
use covalence::model::document::{Document, McpPolicy};
use covalence::model::field::{
    FieldSource, FieldType, FillableField, FontFamilyHint, FontHint, TextStyleSpan,
};
use covalence::model::geometry::{Point, Rect};
use covalence::model::page::{OcrWord, PageGuide, PageState, PlacedImage};
use covalence::model::shape::{Shape, ShapeKind};
use covalence::model::shape_recognize::recognize_or_smooth;
use covalence::model::stroke::{Stroke, StrokePoint, StrokeTool};
use covalence::model::undo::UndoAction;
use covalence::render::canvas::{
    left_rail_hit_rects, right_inspector_hit_rects, Canvas, PenToolKind, RenderExtras, RenderMode,
    RenderState, TinySkiaCanvas, ViewportTransform,
};
use covalence::render::math::draw_latex_field_rendered;
use covalence::render::text::{
    draw_styled_char_rgba, draw_text_rgba, fit_font_size, measure_styled_char_width,
    measure_text_width, wrap_lines, FontAtlas,
};
use covalence::render::theme::Theme;
use covalence::storage::exporter::{export_shareable_pdf_full, ExportOptions};
use covalence::storage::paths::{ensure_original_backup, DocumentPaths};
use covalence::storage::sidecar::{load_sidecar, save_sidecar};
use serde_json::json;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Custom Global Allocator for Exact Per-Stack Heap Attribution
// ---------------------------------------------------------------------------

struct TrackingAllocator;

#[global_allocator]
static GLOBAL: TrackingAllocator = TrackingAllocator;

static TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);

struct StackFrameStats {
    name: &'static str,
    start: Instant,
    alloc_bytes: u64,
    alloc_count: u64,
}

#[derive(Default)]
struct ProfilerState {
    stack: Vec<StackFrameStats>,
    cpu_exclusive_us: BTreeMap<String, u64>,
    ram_exclusive_bytes: BTreeMap<String, u64>,
    ram_exclusive_allocs: BTreeMap<String, u64>,
    in_profiler: bool,
}

thread_local! {
    static PROFILER: RefCell<ProfilerState> = RefCell::new(ProfilerState::default());
}

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() && TRACKING_ENABLED.load(Ordering::Relaxed) {
            let _ = PROFILER.try_with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.in_profiler {
                        if let Some(top) = st.stack.last_mut() {
                            top.alloc_bytes += layout.size() as u64;
                            top.alloc_count += 1;
                        }
                    }
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = System.realloc(ptr, layout, new_size);
        if !new_ptr.is_null() && TRACKING_ENABLED.load(Ordering::Relaxed) {
            let _ = PROFILER.try_with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if !st.in_profiler {
                        if let Some(top) = st.stack.last_mut() {
                            top.alloc_bytes += new_size as u64;
                            top.alloc_count += 1;
                        }
                    }
                }
            });
        }
        new_ptr
    }
}

struct ScopeGuard;

impl ScopeGuard {
    fn enter(name: &'static str) -> Self {
        PROFILER.with(|cell| {
            let mut st = cell.borrow_mut();
            st.in_profiler = true;
            st.stack.push(StackFrameStats {
                name,
                start: Instant::now(),
                alloc_bytes: 0,
                alloc_count: 0,
            });
            st.in_profiler = false;
        });
        Self
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        PROFILER.with(|cell| {
            let mut st = cell.borrow_mut();
            st.in_profiler = true;
            if let Some(frame) = st.stack.pop() {
                let elapsed_us = frame.start.elapsed().as_micros() as u64;
                let mut key = String::with_capacity(96);
                for parent in &st.stack {
                    key.push_str(parent.name);
                    key.push(';');
                }
                key.push_str(frame.name);
                *st.cpu_exclusive_us.entry(key.clone()).or_insert(0) += elapsed_us;
                *st.ram_exclusive_bytes.entry(key.clone()).or_insert(0) += frame.alloc_bytes;
                *st.ram_exclusive_allocs.entry(key).or_insert(0) += frame.alloc_count;
            }
            st.in_profiler = false;
        });
    }
}

struct BenchResult {
    system: &'static str,
    name: &'static str,
    iters: usize,
    total_ms: f64,
    per_iter_ms: f64,
    alloc_kb_per_iter: f64,
    allocs_per_iter: f64,
    extra: String,
}

fn measure<F: FnMut()>(
    system: &'static str,
    name: &'static str,
    iters: usize,
    extra: impl Into<String>,
    mut f: F,
) -> BenchResult {
    let before_bytes = total_recorded_bytes();
    let before_allocs = total_recorded_allocs();
    let t0 = Instant::now();
    {
        let _sys = ScopeGuard::enter(system);
        let _op = ScopeGuard::enter(name);
        for _ in 0..iters {
            f();
        }
    }
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let delta_bytes = total_recorded_bytes().saturating_sub(before_bytes);
    let delta_allocs = total_recorded_allocs().saturating_sub(before_allocs);
    BenchResult {
        system,
        name,
        iters,
        total_ms,
        per_iter_ms: total_ms / iters.max(1) as f64,
        alloc_kb_per_iter: (delta_bytes as f64 / 1024.0) / iters.max(1) as f64,
        allocs_per_iter: (delta_allocs as f64) / iters.max(1) as f64,
        extra: extra.into(),
    }
}

fn total_recorded_bytes() -> u64 {
    PROFILER.with(|c| c.borrow().ram_exclusive_bytes.values().sum())
}

fn total_recorded_allocs() -> u64 {
    PROFILER.with(|c| c.borrow().ram_exclusive_allocs.values().sum())
}

// ---------------------------------------------------------------------------
// Interactive Brendan-Gregg-style SVG Flamegraph Renderer (Pure Rust)
// ---------------------------------------------------------------------------

struct FlameRect {
    depth: usize,
    x_start: u64,
    width: u64,
    label: String,
    full_stack: String,
}

fn render_svg_flamegraph(
    title: &str,
    unit: &str,
    folded: &BTreeMap<String, u64>,
    svg_width: usize,
) -> String {
    let entries: Vec<(&String, u64)> = folded
        .iter()
        .filter(|(_, &v)| v > 0)
        .map(|(k, &v)| (k, v))
        .collect();
    let total: u64 = entries.iter().map(|(_, v)| *v).sum::<u64>().max(1);

    let mut rects: Vec<FlameRect> = Vec::new();
    let mut max_depth = 0usize;

    rects.push(FlameRect {
        depth: 0,
        x_start: 0,
        width: total,
        label: "all".to_string(),
        full_stack: "all".to_string(),
    });

    let mut open: Vec<(String, String, u64, u64)> = Vec::new();
    let mut cursor: u64 = 0;

    for (stack, val) in &entries {
        let parts: Vec<&str> = stack.split(';').collect();
        if parts.len() > max_depth {
            max_depth = parts.len();
        }
        let mut common = 0usize;
        while common < open.len() && common < parts.len() && open[common].1 == parts[common] {
            common += 1;
        }
        while open.len() > common {
            let depth = open.len();
            let (full, label, x_start, width) = open.pop().unwrap();
            rects.push(FlameRect {
                depth,
                x_start,
                width,
                label,
                full_stack: full,
            });
        }
        for item in &mut open {
            item.3 += *val;
        }
        for d in common..parts.len() {
            let full = parts[..=d].join(";");
            open.push((full, parts[d].to_string(), cursor, *val));
        }
        cursor += *val;
    }
    while !open.is_empty() {
        let depth = open.len();
        let (full, label, x_start, width) = open.pop().unwrap();
        rects.push(FlameRect {
            depth,
            x_start,
            width,
            label,
            full_stack: full,
        });
    }

    let frame_h = 22usize;
    let pad_top = 48usize;
    let pad_bottom = 36usize;
    let pad_x = 12usize;
    let usable_w = (svg_width - pad_x * 2) as f64;
    let svg_height = pad_top + (max_depth + 2) * frame_h + pad_bottom;

    let mut out = String::with_capacity(64 * 1024);
    let _ = writeln!(
        out,
        r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" width="{svg_width}" height="{svg_height}" viewBox="0 0 {svg_width} {svg_height}" xmlns="http://www.w3.org/2000/svg">
<style type="text/css">
  .bg {{ fill: #181825; }}
  .title {{ fill: #cdd6f4; font-family: monospace; font-size: 16px; font-weight: bold; }}
  .subtitle {{ fill: #a6adc8; font-family: monospace; font-size: 11px; }}
  .func_g:hover {{ stroke: #ffffff; stroke-width: 1; cursor: pointer; }}
  .label {{ fill: #11111b; font-family: monospace; font-size: 11px; pointer-events: none; }}
</style>
<rect class="bg" x="0" y="0" width="{svg_width}" height="{svg_height}"/>
<text class="title" x="{pad_x}" y="24">{}</text>
<text class="subtitle" x="{pad_x}" y="40">Total: {} {} | Hover any bar for exact stack &amp; percentage</text>"#,
        xml_escape(title),
        total,
        xml_escape(unit)
    );

    for r in &rects {
        let x = pad_x as f64 + (r.x_start as f64 / total as f64) * usable_w;
        let w = (r.width as f64 / total as f64) * usable_w;
        if w < 0.5 {
            continue;
        }
        let y = svg_height - pad_bottom - (r.depth + 1) * frame_h;
        let pct = (r.width as f64 * 100.0) / total as f64;
        let color = flame_color(&r.full_stack, r.depth);
        let tooltip = format!("{} ({} {}, {:.2}%)", r.full_stack, r.width, unit, pct);
        let max_chars = ((w - 6.0) / 6.8).floor() as usize;
        let display_text = if max_chars >= 4 {
            let s = format!("{} ({:.1}%)", r.label, pct);
            if s.len() <= max_chars {
                s
            } else if r.label.len() <= max_chars {
                r.label.clone()
            } else {
                format!("{}..", &r.label[..max_chars.saturating_sub(2)])
            }
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            r#"<g class="func_g"><title>{}</title><rect x="{:.2}" y="{}" width="{:.2}" height="{}" fill="{}" rx="1"/>"#,
            xml_escape(&tooltip),
            x,
            y,
            (w - 0.5).max(0.5),
            frame_h - 1,
            color
        );
        if !display_text.is_empty() {
            let _ = writeln!(
                out,
                r#"<text class="label" x="{:.2}" y="{}">{}</text>"#,
                x + 3.0,
                y + frame_h - 6,
                xml_escape(&display_text)
            );
        }
        out.push_str("</g>\n");
    }

    out.push_str("</svg>\n");
    out
}

fn flame_color(stack: &str, depth: usize) -> String {
    if depth == 0 {
        return "#94e2d5".to_string();
    }
    let mut hash: u64 = 14695981039346656037;
    for b in stack.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    let (base_r, base_g, base_b) = if stack.starts_with("canvas") {
        (243u8, 139u8, 100u8)
    } else if stack.starts_with("text_math") {
        (249, 194, 96)
    } else if stack.starts_with("ocr_detect") {
        (235, 111, 146)
    } else if stack.starts_with("ink_convert") {
        (203, 166, 247)
    } else if stack.starts_with("pdf_engine") {
        (137, 180, 250)
    } else if stack.starts_with("exporter") {
        (250, 179, 135)
    } else if stack.starts_with("sidecar") {
        (166, 227, 161)
    } else if stack.starts_with("model") {
        (245, 194, 231)
    } else if stack.starts_with("app_vim") {
        (148, 226, 213)
    } else if stack.starts_with("grammar") {
        (180, 190, 254)
    } else if stack.starts_with("mcp") {
        (242, 205, 205)
    } else {
        (235, 160, 110)
    };
    let jitter = ((hash % 36) as i16) - 18;
    let r = (base_r as i16 + jitter).clamp(110, 250) as u8;
    let g = (base_g as i16 + (jitter / 2)).clamp(90, 240) as u8;
    let b = (base_b as i16 - (jitter / 2)).clamp(80, 245) as u8;
    format!("#{:02x}{:02x}{:02x}", r, g, b)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// Synthetic Workload Generators (Deterministic & Realistic)
// ---------------------------------------------------------------------------

fn build_karopapier_and_table_pdf(path: &Path) {
    let mut s1 = String::with_capacity(16384);
    s1.push_str("q 0.5 w ");
    for i in 0..45 {
        let y = 780.0 - i as f32 * 14.0;
        let _ = writeln!(s1, "40 {:.1} m 540 {:.1} l", y, y);
    }
    for j in 0..32 {
        let x = 40.0 + j as f32 * 16.0;
        let _ = writeln!(s1, "{:.1} 164 m {:.1} 780 l", x, x);
    }
    s1.push_str("S Q\nBT /F1 10 Tf ");
    for row in 0..25 {
        let y = 790.0 - row as f32 * 26.0;
        let _ = writeln!(
            s1,
            "1 0 0 1 42 {:.1} Tm (Exercise {}: Calculate the derivative and verify result: ___ Name: ___ Date: ___) Tj",
            y, row + 1
        );
    }
    s1.push_str("ET\n");

    let mut s2 = String::with_capacity(8192);
    s2.push_str("BT /F1 11 Tf ");
    for row in 0..40 {
        let y = 780.0 - row as f32 * 17.0;
        let _ = writeln!(
            s2,
            "1 0 0 1 50 {:.1} Tm (Line {}: Digital textbook prose paragraph discussing thermodynamics, entropy, and statistical mechanics in detail.) Tj",
            y, row + 1
        );
    }
    s2.push_str("ET\n");

    write_two_page_pdf(path, &s1, &s2);
}

fn write_two_page_pdf(path: &Path, s1: &str, s2: &str) {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];

    let mut push_obj = |body: &[u8], buf: &mut Vec<u8>| {
        offsets.push(buf.len());
        let id = offsets.len() - 1;
        buf.extend_from_slice(format!("{} 0 obj\n", id).as_bytes());
        buf.extend_from_slice(body);
        buf.extend_from_slice(b"\nendobj\n");
    };

    push_obj(b"<< /Type /Catalog /Pages 2 0 R >>", &mut pdf);
    push_obj(b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>", &mut pdf);
    push_obj(
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>",
        &mut pdf,
    );
    push_obj(
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>",
        &mut pdf,
    );
    push_obj(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        &mut pdf,
    );
    let c1 = format!("<< /Length {} >>\nstream\n{}endstream", s1.len(), s1);
    push_obj(c1.as_bytes(), &mut pdf);
    let c2 = format!("<< /Length {} >>\nstream\n{}endstream", s2.len(), s2);
    push_obj(c2.as_bytes(), &mut pdf);

    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len()).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for &off in &offsets[1..] {
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            offsets.len(),
            xref_pos
        )
        .as_bytes(),
    );
    std::fs::write(path, pdf).expect("write synthetic pdf");
}

fn make_dense_strokes(count: usize, pts_per_stroke: usize) -> Vec<Stroke> {
    let mut strokes = Vec::with_capacity(count);
    for i in 0..count {
        let base_x = 50.0 + ((i % 20) as f32) * 24.0;
        let base_y = 60.0 + ((i / 20) as f32) * 14.0;
        let mut pts = Vec::with_capacity(pts_per_stroke);
        for p in 0..pts_per_stroke {
            let t = p as f32 / pts_per_stroke.max(1) as f32;
            pts.push(StrokePoint::new(
                base_x + t * 22.0,
                base_y + (t * 6.28318).sin() * 4.5,
                0.4 + 0.4 * (t * 3.14159).sin(),
                0.0,
                0.0,
            ));
        }
        strokes.push(Stroke {
            id: (i + 1) as u64,
            page_index: 0,
            tool: if i % 9 == 0 {
                StrokeTool::Highlighter
            } else {
                StrokeTool::Pen
            },
            style: covalence::model::StrokeStyle::Solid,
            color: [20, 40, 180, if i % 9 == 0 { 110 } else { 255 }],
            base_width: if i % 9 == 0 { 14.0 } else { 2.0 },
            points: pts,
            layer_id: 0,
        });
    }
    strokes
}

fn make_sample_png(w: u32, h: u32) -> Vec<u8> {
    let mut pm = tiny_skia::Pixmap::new(w, h).unwrap();
    for (idx, px) in pm.data_mut().chunks_exact_mut(4).enumerate() {
        px[0] = (idx % 251) as u8;
        px[1] = ((idx * 3) % 251) as u8;
        px[2] = ((idx * 7) % 251) as u8;
        px[3] = 255;
    }
    pm.encode_png().unwrap()
}

fn make_rich_test_doc(pdf_path: &Path, num_extra_pages: usize) -> Document {
    let paths = DocumentPaths::for_pdf(pdf_path).unwrap();
    let sha = ensure_original_backup(&paths).unwrap();
    let mut pages = vec![PageState::new_original(0, 595.0, 842.0)];
    pages[0].margin_guide = PageGuide::DotGrid;
    pages[0].margins.right = 180.0;
    pages[0].strokes = make_dense_strokes(180, 60);
    pages[0].shapes = (0..25)
        .map(|i| Shape {
            id: format!("sh_{}", i),
            page_index: 0,
            kind: if i % 2 == 0 {
                ShapeKind::Rectangle {
                    rect: Rect::new(40.0 + (i as f32) * 18.0, 400.0, 40.0, 28.0),
                    label: None,
                    fill: None,
                    rounded: true,
                }
            } else {
                ShapeKind::Ellipse {
                    rect: Rect::new(62.0 + (i as f32) * 16.0, 448.0, 36.0, 24.0),
                    label: None,
                    fill: None,
                }
            },
            stroke_color: [30, 80, 200, 255],
            stroke_width: 1.8,
            stroke_style: covalence::model::StrokeStyle::Solid,
            proposed: false,
            rationale: None,
            layer_id: 0,
        })
        .collect();

    let mut f_latex = FillableField::new(
        0,
        Rect::new(50.0, 520.0, 320.0, 72.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    f_latex.is_math = true;
    f_latex.value =
        r"$$\int_0^\infty \frac{x^{n-1} + \sqrt{x^2 + 1}}{e^x - 1} \, dx = \Gamma(n)\zeta(n) + \begin{pmatrix} a & b \\ c & d \end{pmatrix}$$".to_string();
    pages[0].fields.push(f_latex);

    let mut f_rich = FillableField::new(
        0,
        Rect::new(50.0, 610.0, 480.0, 96.0),
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    f_rich.value = "The quick brown fox jumps over the lazy dog repeatedly to exercise styled rich text measurement, word wrapping, bold italic rendering, and underline spans across multiple lines of editable content inside Covalence.".to_string();
    let mut fh = FontHint::new(FontFamilyHint::Sans, 11.0, None);
    fh.custom_family = Some("DejaVu Sans".to_string());
    fh.bold = true;
    f_rich.font_hint = Some(fh);
    f_rich.style_spans = vec![
        TextStyleSpan {
            start_char: 0,
            end_char: 40,
            font_family: Some("DejaVu Serif".to_string()),
            bold: Some(true),
            italic: Some(true),
            underline: Some(true),
            strikethrough: Some(false),
            size_pt: Some(12.0),
            color: Some([180, 40, 40, 255]),
        },
        TextStyleSpan {
            start_char: 40,
            end_char: 120,
            font_family: Some("DejaVu Sans Mono".to_string()),
            bold: Some(false),
            italic: Some(true),
            underline: Some(false),
            strikethrough: Some(true),
            size_pt: Some(10.5),
            color: Some([30, 60, 160, 255]),
        },
    ];
    pages[0].fields.push(f_rich);

    for i in 0..15 {
        let mut f = FillableField::new(
            0,
            Rect::new(60.0, 100.0 + i as f32 * 26.0, 220.0, 20.0),
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        f.value = format!("Answer line {} with representative sample text", i);
        pages[0].fields.push(f);
    }

    for w in 0..400 {
        pages[0].ocr_words.push(OcrWord {
            text: if w % 11 == 0 {
                "thermodynamics".to_string()
            } else if w % 7 == 0 {
                "equation".to_string()
            } else {
                format!("word{}", w)
            },
            rect: Rect::new(
                40.0 + ((w % 12) as f32) * 42.0,
                50.0 + ((w / 12) as f32) * 18.0,
                36.0,
                12.0,
            ),
            confidence: 95.0,
            font_size: Some(10.0),
            font_name: Some("Helvetica".to_string()),
        });
    }

    pages[0].placed_images.push(PlacedImage {
        id: "snip_1".to_string(),
        rect: Rect::new(610.0, 16.0, 150.0, 100.0),
        width_px: 300,
        height_px: 200,
        png_bytes: make_sample_png(300, 200),
        layer_id: 0,
    });

    for p in 1..=num_extra_pages {
        let mut pg = PageState::new_blank(595.0, 842.0, PageGuide::Ruled);
        for w in 0..120 {
            pg.ocr_words.push(OcrWord {
                text: if w % 13 == 0 {
                    "thermodynamics".to_string()
                } else {
                    format!("p{}w{}", p, w)
                },
                rect: Rect::new(
                    40.0 + ((w % 10) as f32) * 50.0,
                    50.0 + ((w / 10) as f32) * 20.0,
                    40.0,
                    12.0,
                ),
                confidence: 95.0,
                font_size: Some(10.0),
                font_name: None,
            });
        }
        pages.push(pg);
    }

    let mut doc = Document::new(
        paths.live_pdf,
        paths.orig_backup,
        paths.sidecar,
        pages,
        sha,
    );
    doc.mcp_policy = McpPolicy::ThisDocument;
    doc.guide_spacing_pt = 12.0;
    doc
}

fn make_frame_state<'a>(
    doc: &'a Document,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    config: &'a AppConfig,
    theme: &'a Theme,
    page_tiles: &'a [(usize, &'a [u8], u32, u32)],
    invert_paper: bool,
    active_stroke: Option<&'a Stroke>,
    hover_screen_pos: Option<Point>,
) -> RenderState<'a> {
    let mut extras = RenderExtras::default();
    extras.invert_paper = invert_paper;
    extras.use_docked_chrome = true;
    extras.show_left_rail = true;
    extras.right_panel_folded = false;
    extras.right_panel_width = 240.0;
    extras.right_section_weights = [1.0; 7];
    RenderState {
        doc,
        page_index: 0,
        hover_page_index: 0,
        zoom,
        pan_x,
        pan_y,
        scale_factor: 1.0,
        page_tiles,
        mode: RenderMode::Pen,
        focused_field: None,
        insert_cursor_char: 0,
        insert_selection: None,
        pen_tool: PenToolKind::Pen,
        pen_color: [20, 40, 180, 255],
        pen_width: 2.0,
        highlighter_color: [255, 232, 72, 110],
        highlighter_width: 16.0,
        eraser_radius: 12.0,
        pressure_gamma: 0.85,
        active_stroke,
        draft_shape: None,
        selection_rect: None,
        selected_strokes: &[],
        selected_shapes: &[],
        hover_pos: None,
        hover_screen_pos,
        min_font_size_pt: 7.0,
        hint_labels: &[],
        search_matches: &[],
        text_selection_page: None,
        text_selection_rects: &[],
        ime_preedit: None,
        pan_grab_active: false,
        palette_colors: &config.pen_colors,
        active_color_idx: 0,
        toolbar_folded: false,
        toolbar_cols: 3,
        toolbar_color_rows: 4,
        toolbar_y_offset: 0.0,
        color_picker_open: false,
        picker_hsv: (0.0, 0.0, 0.1),
        active_margin_drag: None,
        quick_actions_anchor: None,
        quick_actions: &[],
        command_line: None,
        command_suggestions: &[],
        command_suggest_selected: 0,
        command_autofill: None,
        status_toast: None,
        scan_status: "Ready",
        copen_open: false,
        copen_selected: 0,
        settings_open: false,
        settings_selected: 0,
        settings_rows: &[],
        help_open: false,
        help_scroll: 0,
        help_lines: &[],
        pinned_popover_field: None,
        force_default_font: false,
        theme,
        extras,
    }
}

fn make_handwritten_digit_strokes() -> Vec<Stroke> {
    let s1 = Stroke {
        id: 1,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(100.0, 100.0, 0.6, 0.0, 0.0),
            StrokePoint::new(120.0, 98.0, 0.6, 0.0, 0.0),
            StrokePoint::new(122.0, 112.0, 0.6, 0.0, 0.0),
            StrokePoint::new(100.0, 132.0, 0.6, 0.0, 0.0),
            StrokePoint::new(125.0, 132.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let s2 = Stroke {
        id: 2,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(145.0, 116.0, 0.6, 0.0, 0.0),
            StrokePoint::new(165.0, 116.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let s3 = Stroke {
        id: 3,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(155.0, 105.0, 0.6, 0.0, 0.0),
            StrokePoint::new(155.0, 127.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    let s4 = Stroke {
        id: 4,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [0, 0, 0, 255],
        base_width: 2.5,
        points: vec![
            StrokePoint::new(185.0, 100.0, 0.6, 0.0, 0.0),
            StrokePoint::new(205.0, 102.0, 0.6, 0.0, 0.0),
            StrokePoint::new(192.0, 115.0, 0.6, 0.0, 0.0),
            StrokePoint::new(206.0, 126.0, 0.6, 0.0, 0.0),
            StrokePoint::new(184.0, 132.0, 0.6, 0.0, 0.0),
        ],
        layer_id: 0,
    };
    vec![s1, s2, s3, s4]
}

fn main() {
    let tag = std::env::args().nth(1).unwrap_or_else(|| "baseline".to_string());
    let out_dir = PathBuf::from(".agents/hillclimbing/flamegraphs");
    std::fs::create_dir_all(&out_dir).expect("create flamegraphs dir");

    let tmp = TempDir::new().expect("tempdir");
    let worksheet_src = Path::new(".scratch/covalence/bench/worksheet.pdf");
    let worksheet_pdf = tmp.path().join("worksheet.pdf");
    std::fs::copy(worksheet_src, &worksheet_pdf).expect("copy worksheet.pdf");

    let synth_pdf = tmp.path().join("karopapier_and_prose.pdf");
    build_karopapier_and_table_pdf(&synth_pdf);

    let mut results: Vec<BenchResult> = Vec::new();
    TRACKING_ENABLED.store(true, Ordering::Relaxed);

    // =========================================================================
    // 1. Cold Startup + First Frame
    // =========================================================================
    results.push(measure("startup", "cold_open_and_first_frame", 1, "800x600", || {
        let cfg = AppConfig::default();
        let theme = Theme::load_for_mode(cfg.theme_mode);
        let engine = PdfiumEngine::open(&worksheet_pdf).unwrap();
        let (w, h) = engine.page_size(0).unwrap();
        let paths = DocumentPaths::for_pdf(&worksheet_pdf).unwrap();
        let sha = ensure_original_backup(&paths).unwrap();
        let doc = Document::new(
            paths.live_pdf,
            paths.orig_backup,
            paths.sidecar,
            vec![PageState::new_original(0, w, h)],
            sha,
        );
        let mut tc = TileCache::new(64 * 1024 * 1024);
        let tile = tc.insert(
            covalence::engine::pdf::TileKey {
                orig_page_index: 0,
                dpi_bucket: 144,
            },
            engine.render_page(0, 144.0).unwrap(),
        );
        let tiles_slice = [(0usize, tile.rgba.as_slice(), tile.width, tile.height)];
        let mut canvas = TinySkiaCanvas::new();
        let mut buf = vec![0u8; 800 * 600 * 4];
        let st = make_frame_state(&doc, 1.0, 0.0, 0.0, &cfg, &theme, &tiles_slice, false, None, None);
        let _ = canvas.render_frame(&mut buf, 800, 600, &st);
    }));

    let config = AppConfig::default();
    let theme = Theme::load_for_mode(config.theme_mode);
    let pdf_engine = PdfiumEngine::open(&worksheet_pdf).unwrap();
    let synth_engine = PdfiumEngine::open(&synth_pdf).unwrap();
    let tile_144 = pdf_engine.render_page(0, 144.0).unwrap();
    let tile_288 = pdf_engine.render_page(0, 288.0).unwrap();
    let tiles_144 = [(0usize, tile_144.rgba.as_slice(), tile_144.width, tile_144.height)];
    let tiles_288 = [(0usize, tile_288.rgba.as_slice(), tile_288.width, tile_288.height)];

    // =========================================================================
    // 2. PDF Engine & C Bridge
    // =========================================================================
    results.push(measure("pdf_engine", "render_page_144dpi", 8, "A4 144 DPI", || {
        let _ = pdf_engine.render_page(0, 144.0).unwrap();
    }));
    results.push(measure("pdf_engine", "render_page_288dpi", 4, "A4 288 DPI", || {
        let _ = pdf_engine.render_page(0, 288.0).unwrap();
    }));
    results.push(measure("pdf_engine", "extract_digital_dense", 10, "karopapier page", || {
        let _ = synth_engine.extract_digital(0).unwrap();
    }));

    // =========================================================================
    // 3. OCR & Vector Field Detection
    // =========================================================================
    let ocr_backend = HybridOcrBackend::new("eng", None);
    let digital_karo = synth_engine.extract_digital(0).unwrap();
    let digital_prose = synth_engine.extract_digital(1).unwrap();
    let karo_img = synth_engine.render_page(0, 150.0).unwrap();
    let prose_img = synth_engine.render_page(1, 150.0).unwrap();

    results.push(measure("ocr_detect", "scan_karopapier_grid_45x32", 3, "45x32 grid + 250 words", || {
        let _ = ocr_backend.scan_page(0, 595.0, 842.0, Some(&digital_karo), None);
    }));
    results.push(measure("ocr_detect", "scan_prose_page_with_raster", 3, "digital prose w/ 0 paths", || {
        let _ = ocr_backend.scan_page(1, 595.0, 842.0, Some(&digital_prose), Some(&prose_img));
    }));
    results.push(measure("ocr_detect", "scan_cv_morphology_150dpi", 2, "Leptonica CV + OCR", || {
        let _ = ocr_backend.scan_page(0, 595.0, 842.0, None, Some(&karo_img));
    }));

    // =========================================================================
    // 4. Ink-to-Text & Ink-to-Math
    // =========================================================================
    let hw_strokes = make_handwritten_digit_strokes();
    results.push(measure("ink_convert", "handwriting_to_math", 1, "2 + 3 strokes", || {
        let _ = convert_strokes_to_field(0, &hw_strokes, &ocr_backend, true);
    }));
    results.push(measure("ink_convert", "handwriting_to_text", 1, "2 + 3 strokes", || {
        let _ = convert_strokes_to_field(0, &hw_strokes, &ocr_backend, false);
    }));

    // =========================================================================
    // 5. Text, Rich Styled Font & LaTeX Math Rendering
    // =========================================================================
    let atlas = FontAtlas::new(None);
    let sample_para = "The quick brown fox jumps over the lazy dog repeatedly to test text measurement, wrapping, fitting, and styled glyph rasterization performance across realistic multi-line paragraphs.";
    results.push(measure("text_math", "wrap_and_fit_font_size", 40, "180 chars", || {
        let sz = fit_font_size(atlas.font(FontFamilyHint::Sans), sample_para, 260.0, 14.0, 7.0);
        let _ = wrap_lines(atlas.font(FontFamilyHint::Sans), sample_para, sz, 260.0);
        let _ = measure_text_width(&atlas, FontFamilyHint::Sans, sample_para, sz);
    }));
    let mut text_pm = tiny_skia::Pixmap::new(600, 160).unwrap();
    results.push(measure("text_math", "draw_styled_chars_custom_font", 15, "180 styled chars (bold+italic)", || {
        let mut x = 4.0f32;
        for ch in sample_para.chars() {
            let adv = measure_styled_char_width(&atlas, FontFamilyHint::Sans, Some("DejaVu Sans"), true, true, ch, 14.0);
            draw_styled_char_rgba(&mut text_pm.as_mut(), &atlas, FontFamilyHint::Sans, Some("DejaVu Sans"), true, true, ch, x, 30.0, 14.0, [20, 20, 20, 255]);
            x += adv;
            if x > 560.0 { x = 4.0; }
        }
    }));
    results.push(measure("text_math", "draw_plain_text_rgba", 30, "180 chars", || {
        draw_text_rgba(&mut text_pm.as_mut(), &atlas, FontFamilyHint::Sans, sample_para, 4.0, 60.0, 14.0, [20, 20, 20, 255]);
    }));
    let latex_expr = r"$$\int_0^\infty \frac{x^{n-1} + \sqrt{x^2 + 1}}{e^x - 1} \, dx = \Gamma(n)\zeta(n) + \begin{pmatrix} a & b \\ c & d \end{pmatrix}$$";
    let mut math_pm = tiny_skia::Pixmap::new(640, 160).unwrap();
    results.push(measure("text_math", "draw_latex_field_rendered", 30, "nested frac+sqrt+matrix", || {
        draw_latex_field_rendered(&mut math_pm, &atlas, latex_expr, Rect::new(4.0, 4.0, 632.0, 152.0), 4.0, 16.0, 7.0, [20, 20, 20, 255]);
    }));

    // =========================================================================
    // 6. Canvas Rendering: Full, Dark-Invert, DotGrid, Pan, Zoom, Pen
    // =========================================================================
    let mut rich_doc = make_rich_test_doc(&worksheet_pdf, 200);
    let mut canvas = TinySkiaCanvas::new();
    let mut fb_1080p = vec![0u8; 1920 * 1080 * 4];

    results.push(measure("canvas", "full_frame_dense_dotgrid_light", 6, "1080p, 180 strokes, DotGrid, 201pp", || {
        rich_doc.bump_revision();
        let st = make_frame_state(&rich_doc, 1.3, 40.0, 20.0, &config, &theme, &tiles_144, false, None, None);
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
    }));

    results.push(measure("canvas", "full_frame_dark_invert", 6, "1080p Invert-Paper", || {
        rich_doc.bump_revision();
        let st = make_frame_state(&rich_doc, 1.3, 40.0, 20.0, &config, &theme, &tiles_144, true, None, None);
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
    }));

    let mut pan_i = 0usize;
    results.push(measure("canvas", "pan_fast_path_1080p", 30, "1080p 201pp circular pan", || {
        let ang = (pan_i as f32) * 0.25;
        let st = make_frame_state(&rich_doc, 1.3, 60.0 + ang.cos() * 40.0, 40.0 + ang.sin() * 40.0, &config, &theme, &tiles_144, false, None, Some(Point::new(500.0, 400.0)));
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
        pan_i += 1;
    }));

    let mut zpan_i = 0usize;
    results.push(measure("canvas", "zoomed_3x_tiled_pan_1080p", 12, "1080p 3.0x tiled pan", || {
        let st = make_frame_state(&rich_doc, 3.0, -100.0 - (zpan_i as f32) * 28.0, -100.0 - (zpan_i as f32) * 22.0, &config, &theme, &tiles_288, false, None, None);
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
        zpan_i += 1;
    }));

    let mut zm_i = 0usize;
    results.push(measure("canvas", "live_zoom_fast_path_1080p", 24, "1080p 1.0x..3.2x", || {
        let z = 1.0 + (zm_i as f32) * 0.09;
        let st = make_frame_state(&rich_doc, z, 40.0, 20.0, &config, &theme, &tiles_144, false, None, None);
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
        zm_i += 1;
    }));

    let st_base = make_frame_state(&rich_doc, 1.3, 40.0, 20.0, &config, &theme, &tiles_144, false, None, None);
    let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st_base);
    let mut live_stroke = Stroke {
        id: 99999,
        page_index: 0,
        tool: StrokeTool::Pen,
        style: covalence::model::StrokeStyle::Solid,
        color: [20, 40, 200, 255],
        base_width: 2.5,
        points: vec![],
        layer_id: 0,
    };
    let mut pen_i = 0usize;
    results.push(measure("canvas", "live_active_pen_stroke_1080p", 40, "growing 40..240pt stroke", || {
        for k in 0..6 {
            let idx = pen_i * 6 + k;
            live_stroke.points.push(StrokePoint::new(
                80.0 + (idx as f32) * 1.4,
                250.0 + ((idx as f32) * 0.15).sin() * 25.0,
                0.4 + 0.5 * ((idx as f32) * 0.1).cos().abs(),
                0.0,
                0.0,
            ));
        }
        let st = make_frame_state(&rich_doc, 1.3, 40.0, 20.0, &config, &theme, &tiles_144, false, Some(&live_stroke), Some(Point::new(400.0, 350.0)));
        let _ = canvas.render_frame(&mut fb_1080p, 1920, 1080, &st);
        pen_i += 1;
    }));

    results.push(measure("canvas", "viewport_visible_pages_201pp", 200, "201-page doc", || {
        let vp = ViewportTransform::new(1920, 1080, 1.0, 0.0, -85000.0);
        let _ = vp.visible_pages(&rich_doc);
        let _ = vp.closest_page_to_center(&rich_doc);
    }));

    // =========================================================================
    // 7. Model Hot Paths: Dense Eraser, Shape Recognition, Style Queries, Undo
    // =========================================================================
    let mut erase_doc = make_rich_test_doc(&worksheet_pdf, 0);
    erase_doc.pages[0].strokes = make_dense_strokes(600, 120);
    let mut er_i = 0usize;
    results.push(measure("model", "erase_at_live_600_strokes", 60, "600 strokes x 120 pts", || {
        if er_i % 20 == 0 {
            erase_doc.begin_erase_session(0);
        }
        let x = 50.0 + (er_i as f32) * 8.0;
        let y = 70.0 + ((er_i % 15) as f32) * 16.0;
        let _ = erase_doc.erase_at_live(0, Point::new(x, y), 10.0);
        if er_i % 20 == 19 {
            let _ = erase_doc.commit_erase_session();
        }
        er_i += 1;
    }));

    let noisy_stroke = make_dense_strokes(1, 240).pop().unwrap();
    results.push(measure("model", "recognize_or_smooth_240pts", 100, "240-pt stroke", || {
        let _ = recognize_or_smooth(&noisy_stroke, "sh_rec".to_string());
    }));

    let rich_field = rich_doc.pages[0].fields[1].clone();
    results.push(measure("model", "field_style_at_char_loop", 100, "200 chars x style_at_char", || {
        for ci in 0..200 {
            let _ = rich_field.style_at_char(ci, FontFamilyHint::Sans, 11.0, [20, 20, 20, 255]);
        }
    }));

    let mut undo_doc = make_rich_test_doc(&worksheet_pdf, 0);
    results.push(measure("model", "undo_push_550_actions", 1, "overflows 512 ring", || {
        for i in 0..550 {
            undo_doc.execute(UndoAction::RotatePage {
                page_index: 0,
                old_deg: ((i % 4) * 90) as u16,
                new_deg: (((i + 1) % 4) * 90) as u16,
            });
        }
    }));

    // =========================================================================
    // 8. App / Vim / Hit-Rects / Live Search / Config
    // =========================================================================
    results.push(measure("app_vim", "right_inspector_and_rail_hit_rects", 200, "144 colors + 201pp", || {
        let _ = left_rail_hit_rects(1920.0, 1080.0, false);
        let _ = right_inspector_hit_rects(
            1920.0,
            1080.0,
            false,
            240.0,
            false,
            (280.0, 520.0),
            [1.0; 7],
            144,
            12,
            201,
            0,
            20,
            &[],
            &[],
            0,
        );
    }));

    let mut ctrl = AppController::new(&config);
    ctrl.search_query = "thermo".to_string();
    results.push(measure("app_vim", "live_search_201_pages", 30, "24,400 OCR words", || {
        ctrl.run_search(&rich_doc);
    }));

    let cfg_path = tmp.path().join("config.toml");
    results.push(measure("app_vim", "config_save_and_load_toml", 20, "288-slot color arrays", || {
        let _ = config.save_to(&cfg_path);
        let _ = AppConfig::load_from(&cfg_path);
    }));

    // =========================================================================
    // 9. Grammar Checker (8-lang Offline Engine)
    // =========================================================================
    let grammar_sample = "This is a teh sample paragraph with with some repeated words and recieve typos to test grammar checking speed across a realistic paragraph of text that an user might type in a homework worksheet. Because recieve and seperate are common mistakes, the checker scans every single token carefully.";
    results.push(measure("grammar", "check_text_paragraph_en", 50, "46 words EN", || {
        let _ = check_text(grammar_sample, CheckLanguage::English);
    }));

    // =========================================================================
    // 10. Storage: Sidecar v5 Save & Load
    // =========================================================================
    let sidecar_doc = make_rich_test_doc(&worksheet_pdf, 10);
    results.push(measure("sidecar", "save_sidecar_v5_zstd", 5, "11pp + 180 strokes + PNG snip", || {
        save_sidecar(&sidecar_doc, true).unwrap();
    }));
    let sc_path = sidecar_doc.sidecar_path.clone();
    results.push(measure("sidecar", "load_sidecar_v5_zstd", 5, "11pp + 180 strokes + PNG snip", || {
        let _ = load_sidecar(&sc_path).unwrap();
    }));

    // =========================================================================
    // 11. Storage: WYSIWYG Shareable PDF Export (Light & Dark Invert)
    // =========================================================================
    let mut export_doc = make_rich_test_doc(&worksheet_pdf, 2);
    let out_light = tmp.path().join("export_light.pdf");
    let out_dark = tmp.path().join("export_dark.pdf");
    results.push(measure("exporter", "export_pdf_wysiwyg_light", 2, "3pp + strokes + LaTeX + rich + snip", || {
        let opts = ExportOptions {
            force_overwrite: true,
            invert_dark: false,
            ..Default::default()
        };
        let _ = export_shareable_pdf_full(&mut export_doc, &out_light, &opts, Some(&atlas)).unwrap();
    }));
    results.push(measure("exporter", "export_pdf_wysiwyg_dark_invert", 1, "3pp 216 DPI dark invert", || {
        let opts = ExportOptions {
            force_overwrite: true,
            invert_dark: true,
            ..Default::default()
        };
        let _ = export_shareable_pdf_full(&mut export_doc, &out_dark, &opts, Some(&atlas)).unwrap();
    }));

    // =========================================================================
    // 12. MCP Server Tools
    // =========================================================================
    let mut mcp_doc = make_rich_test_doc(&worksheet_pdf, 40);
    results.push(measure("mcp", "tool_get_document_overview_41pp", 15, "41 pages", || {
        let _ = execute_tool_on_doc(&mut mcp_doc, Some(&pdf_engine), Some(&ocr_backend), "get_document_overview", &json!({})).unwrap();
    }));
    results.push(measure("mcp", "tool_search_document_41pp", 15, "41 pages", || {
        let _ = execute_tool_on_doc(&mut mcp_doc, Some(&pdf_engine), Some(&ocr_backend), "search_document", &json!({"query": "thermo", "max_results": 10})).unwrap();
    }));
    results.push(measure("mcp", "tool_get_page_image_png", 4, "144 DPI PNG + base64", || {
        let _ = execute_tool_on_doc(&mut mcp_doc, Some(&pdf_engine), Some(&ocr_backend), "get_page_image", &json!({"page": 1, "dpi": 144.0})).unwrap();
    }));

    TRACKING_ENABLED.store(false, Ordering::Relaxed);

    // =========================================================================
    // Emit Folded Stacks, Interactive SVG Flamegraphs & Markdown Report
    // =========================================================================
    let (cpu_folded, ram_folded) = PROFILER.with(|c| {
        let st = c.borrow();
        let cpu: BTreeMap<String, u64> = st
            .cpu_exclusive_us
            .iter()
            .filter(|(k, _)| k.contains(';'))
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        let ram: BTreeMap<String, u64> = st
            .ram_exclusive_bytes
            .iter()
            .filter(|(k, _)| k.contains(';'))
            .map(|(k, &v)| (k.clone(), v / 1024))
            .collect();
        (cpu, ram)
    });

    let cpu_svg = render_svg_flamegraph(
        &format!("Covalence CPU Flamegraph ({})", tag),
        "us",
        &cpu_folded,
        1400,
    );
    let ram_svg = render_svg_flamegraph(
        &format!("Covalence Heap RAM Allocation Flamegraph ({})", tag),
        "KiB",
        &ram_folded,
        1400,
    );

    std::fs::write(out_dir.join(format!("cpu_flamegraph_{}.svg", tag)), cpu_svg).unwrap();
    std::fs::write(out_dir.join(format!("ram_flamegraph_{}.svg", tag)), ram_svg).unwrap();

    let mut cpu_txt = String::new();
    for (k, v) in &cpu_folded {
        let _ = writeln!(cpu_txt, "{} {}", k, v);
    }
    std::fs::write(out_dir.join(format!("cpu_folded_{}.txt", tag)), cpu_txt).unwrap();

    let mut ram_txt = String::new();
    for (k, v) in &ram_folded {
        let _ = writeln!(ram_txt, "{} {}", k, v);
    }
    std::fs::write(out_dir.join(format!("ram_folded_{}.txt", tag)), ram_txt).unwrap();

    let light_pdf_kb = std::fs::metadata(&out_light).map(|m| m.len() as f64 / 1024.0).unwrap_or(0.0);
    let dark_pdf_kb = std::fs::metadata(&out_dark).map(|m| m.len() as f64 / 1024.0).unwrap_or(0.0);
    let sidecar_kb = std::fs::metadata(&sc_path).map(|m| m.len() as f64 / 1024.0).unwrap_or(0.0);

    let mut report = String::new();
    let _ = writeln!(report, "# Covalence Performance & RAM Profile ({})\n", tag);
    let _ = writeln!(report, "| System | Benchmark | Iters | Total (ms) | Per-Iter (ms) | Heap Alloc / Iter (KiB) | Allocs / Iter | Notes |");
    let _ = writeln!(report, "|---|---|---:|---:|---:|---:|---:|---|");
    for r in &results {
        let _ = writeln!(
            report,
            "| `{}` | `{}` | {} | {:.2} | {:.3} | {:.1} | {:.0} | {} |",
            r.system, r.name, r.iters, r.total_ms, r.per_iter_ms, r.alloc_kb_per_iter, r.allocs_per_iter, r.extra
        );
    }
    let _ = writeln!(report, "\n## Artifact Sizes");
    let _ = writeln!(report, "- Exported Light PDF: **{:.1} KiB**", light_pdf_kb);
    let _ = writeln!(report, "- Exported Dark-Invert PDF: **{:.1} KiB**", dark_pdf_kb);
    let _ = writeln!(report, "- Sidecar v5 (Zstd): **{:.1} KiB**", sidecar_kb);
    let _ = writeln!(report, "- `size_of::<UndoAction>()`: **{} bytes**", std::mem::size_of::<UndoAction>());
    let _ = writeln!(report, "- `size_of::<Stroke>()`: **{} bytes**", std::mem::size_of::<Stroke>());
    let _ = writeln!(report, "- `size_of::<FillableField>()`: **{} bytes**", std::mem::size_of::<FillableField>());

    std::fs::write(out_dir.join(format!("report_{}.md", tag)), &report).unwrap();
    println!("{}", report);
    println!("Flamegraphs written to {}/", out_dir.display());
}
