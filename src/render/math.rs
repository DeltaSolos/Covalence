use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tiny_skia::Pixmap;

use crate::model::{FontFamilyHint, Point, Rect};
use crate::render::text::{
    draw_handwritten_text_rgba, draw_text_rgba, handwritten_font_cache_ptr,
    handwritten_line_metrics, measure_handwritten_text_width, measure_text_width, FontAtlas,
};

const LATEX_PARSE_CACHE_CAP: usize = 64;
const MATH_LAYOUT_CACHE_CAP: usize = 16;

#[derive(Debug, Clone)]
enum ParsedSegment {
    Math(MathNode),
    Prose(String),
}

struct ParsedLatexDoc {
    lines: Vec<Vec<ParsedSegment>>,
}

struct LatexParseCache {
    entries: HashMap<String, (Arc<ParsedLatexDoc>, u64)>,
    tick: u64,
}

impl LatexParseCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    fn get_or_parse(&mut self, value: &str) -> Arc<ParsedLatexDoc> {
        if let Some((doc, last_used)) = self.entries.get_mut(value) {
            self.tick = self.tick.wrapping_add(1);
            *last_used = self.tick;
            return Arc::clone(doc);
        }
        let lines: Vec<Vec<ParsedSegment>> = value
            .lines()
            .map(|line| {
                split_math_segments(line)
                    .into_iter()
                    .map(|(is_m, s)| {
                        if is_m {
                            ParsedSegment::Math(parse_latex_math(&s))
                        } else {
                            ParsedSegment::Prose(s)
                        }
                    })
                    .collect()
            })
            .collect();
        let doc = Arc::new(ParsedLatexDoc { lines });
        if self.entries.len() >= LATEX_PARSE_CACHE_CAP {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries
            .insert(value.to_string(), (Arc::clone(&doc), self.tick));
        doc
    }
}

fn get_parsed_latex_doc(value: &str) -> Arc<ParsedLatexDoc> {
    static CACHE: OnceLock<Mutex<LatexParseCache>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(LatexParseCache::new()));
    if let Ok(mut guard) = lock.lock() {
        guard.get_or_parse(value)
    } else {
        Arc::new(ParsedLatexDoc {
            lines: value
                .lines()
                .map(|line| {
                    split_math_segments(line)
                        .into_iter()
                        .map(|(is_m, s)| {
                            if is_m {
                                ParsedSegment::Math(parse_latex_math(&s))
                            } else {
                                ParsedSegment::Prose(s)
                            }
                        })
                        .collect()
                })
                .collect(),
        })
    }
}

/// Flat reusable arena for single-pass `O(N)` bottom-up measured math layout with zero
/// per-call heap allocations once warmed.
#[derive(Clone, Copy, Default)]
struct MeasuredNodeEntry {
    metrics: MathBoxMetrics,
    /// Number of entries in `nodes` occupied by this node + all descendants.
    subtree_len: u32,
}

#[derive(Clone, Copy, Default)]
struct MeasuredMatrixLayout {
    col_start: u32,
    col_end: u32,
    row_start: u32,
    row_end: u32,
    total_h: f32,
}

#[derive(Default)]
struct MathLayoutArena {
    nodes: Vec<MeasuredNodeEntry>,
    matrices: Vec<MeasuredMatrixLayout>,
    floats: Vec<f32>,
    pairs: Vec<(f32, f32)>,
    prose_widths: Vec<f32>,
    line_dims: Vec<(f32, f32, f32)>,
}

impl MathLayoutArena {
    fn clear(&mut self) {
        self.nodes.clear();
        self.matrices.clear();
        self.floats.clear();
        self.pairs.clear();
        self.prose_widths.clear();
        self.line_dims.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutCacheKey {
    serif_font_ptr: usize,
    sans_font_ptr: usize,
    avail_w_q: i32,
    avail_h_q: i32,
    base_px_q: i32,
    min_px_q: i32,
    handwritten: bool,
}

struct CachedMathLayout {
    raw_value: String,
    parsed: Arc<ParsedLatexDoc>,
    key: LayoutCacheKey,
    px: f32,
    total_h: f32,
    arena: MathLayoutArena,
    last_used: u64,
}

#[derive(Default)]
struct MathLayoutCache {
    entries: Vec<CachedMathLayout>,
    tick: u64,
}

thread_local! {
    static MATH_ARENA: RefCell<MathLayoutArena> = RefCell::new(MathLayoutArena::default());
    static MATH_LAYOUT_CACHE: RefCell<MathLayoutCache> = RefCell::new(MathLayoutCache::default());
}

#[inline(always)]
fn div255(x: u32) -> u32 {
    ((x + 128) * 257) >> 16
}

#[inline(always)]
fn blend_pixel_cov(data: &mut [u8], idx: usize, color: [u8; 4], cov: u32) {
    if cov == 0 {
        return;
    }
    let ca = color[3] as u32;
    let src_a = if ca == 255 { cov } else { div255(cov * ca) };
    if src_a == 0 {
        return;
    }
    let cr = color[0] as u32;
    let cg = color[1] as u32;
    let cb = color[2] as u32;
    if src_a == 255 {
        data[idx] = cr as u8;
        data[idx + 1] = cg as u8;
        data[idx + 2] = cb as u8;
        data[idx + 3] = 255;
    } else {
        let inv_a = 255 - src_a;
        let dr = data[idx] as u32;
        let dg = data[idx + 1] as u32;
        let db = data[idx + 2] as u32;
        let da = data[idx + 3] as u32;
        data[idx] = div255(cr * src_a + dr * inv_a) as u8;
        data[idx + 1] = div255(cg * src_a + dg * inv_a) as u8;
        data[idx + 2] = div255(cb * src_a + db * inv_a) as u8;
        data[idx + 3] = (src_a + div255(da * inv_a)).min(255) as u8;
    }
}

/// Zero-allocation direct anti-aliased segment rasterizer for math rules, radicals, accents,
/// and tall delimiters (eliminates `tiny_skia::PathBuilder` + `stroke_path` heap allocations).
fn draw_aa_segment(pixmap: &mut Pixmap, a: Point, b: Point, color: [u8; 4], width: f32) {
    if color[3] == 0 || width <= 0.0 {
        return;
    }
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pw_usize = pw as usize;
    let data = pixmap.data_mut();
    let half_w = width * 0.5;
    let dx = b.x - a.x;
    let dy = b.y - a.y;

    // Fast path: axis-aligned horizontal bar (fraction bar, vinculum overbar, `\bar`, `\vec` stem)
    if dy.abs() < 1e-3 {
        let x0 = a.x.min(b.x);
        let x1 = a.x.max(b.x);
        let y_mid = (a.y + b.y) * 0.5;
        let ix0 = (x0.floor() as i32).max(0);
        let ix1 = (x1.ceil() as i32).min(pw - 1);
        let iy0 = ((y_mid - half_w - 0.5).floor() as i32).max(0);
        let iy1 = ((y_mid + half_w + 0.5).ceil() as i32).min(ph - 1);
        if ix0 > ix1 || iy0 > iy1 {
            return;
        }
        for py in iy0..=iy1 {
            let cy = py as f32 + 0.5;
            let cov_y = (half_w + 0.5 - (cy - y_mid).abs()).clamp(0.0, 1.0);
            if cov_y <= 0.0 {
                continue;
            }
            let row = py as usize * pw_usize;
            for px in ix0..=ix1 {
                let cx = px as f32 + 0.5;
                let cov_x = ((cx + 0.5 - x0).min(x1 - (cx - 0.5))).clamp(0.0, 1.0);
                let cov = (cov_x * cov_y * 255.0 + 0.5) as u32;
                if cov > 0 {
                    blend_pixel_cov(data, (row + px as usize) * 4, color, cov);
                }
            }
        }
        return;
    }

    // Fast path: axis-aligned vertical bar (`|` delimiter)
    if dx.abs() < 1e-3 {
        let y0 = a.y.min(b.y);
        let y1 = a.y.max(b.y);
        let x_mid = (a.x + b.x) * 0.5;
        let ix0 = ((x_mid - half_w - 0.5).floor() as i32).max(0);
        let ix1 = ((x_mid + half_w + 0.5).ceil() as i32).min(pw - 1);
        let iy0 = (y0.floor() as i32).max(0);
        let iy1 = (y1.ceil() as i32).min(ph - 1);
        if ix0 > ix1 || iy0 > iy1 {
            return;
        }
        for py in iy0..=iy1 {
            let cy = py as f32 + 0.5;
            let cov_y = ((cy + 0.5 - y0).min(y1 - (cy - 0.5))).clamp(0.0, 1.0);
            if cov_y <= 0.0 {
                continue;
            }
            let row = py as usize * pw_usize;
            for px in ix0..=ix1 {
                let cx = px as f32 + 0.5;
                let cov_x = (half_w + 0.5 - (cx - x_mid).abs()).clamp(0.0, 1.0);
                let cov = (cov_x * cov_y * 255.0 + 0.5) as u32;
                if cov > 0 {
                    blend_pixel_cov(data, (row + px as usize) * 4, color, cov);
                }
            }
        }
        return;
    }

    // General diagonal segment: sweep tight perpendicular band along major axis
    let len2 = dx * dx + dy * dy;
    let inv_len2 = 1.0 / len2;
    let pad = half_w + 1.25;
    let r_outer = half_w + 0.5;
    let r_outer2 = r_outer * r_outer;
    let r_inner = (half_w - 0.5).max(0.0);
    let r_inner2 = r_inner * r_inner;

    if dx.abs() >= dy.abs() {
        let (p0, p1) = if a.x <= b.x { (a, b) } else { (b, a) };
        let slope = (p1.y - p0.y) / (p1.x - p0.x);
        let ix0 = ((p0.x - pad).floor() as i32).max(0);
        let ix1 = ((p1.x + pad).ceil() as i32).min(pw - 1);
        let band = (pad * (1.0 + slope * slope).sqrt()).ceil() as i32 + 1;
        for px in ix0..=ix1 {
            let cx = px as f32 + 0.5;
            let t_x = ((cx - p0.x) / (p1.x - p0.x)).clamp(0.0, 1.0);
            let y_est = p0.y + t_x * (p1.y - p0.y);
            let iy0 = ((y_est.floor() as i32) - band).max(0);
            let iy1 = ((y_est.ceil() as i32) + band).min(ph - 1);
            for py in iy0..=iy1 {
                let cy = py as f32 + 0.5;
                let t = (((cx - a.x) * dx + (cy - a.y) * dy) * inv_len2).clamp(0.0, 1.0);
                let nx = a.x + t * dx - cx;
                let ny = a.y + t * dy - cy;
                let d2 = nx * nx + ny * ny;
                if d2 < r_outer2 {
                    let cov = if d2 <= r_inner2 {
                        255
                    } else {
                        ((r_outer - d2.sqrt()).clamp(0.0, 1.0) * 255.0 + 0.5) as u32
                    };
                    if cov > 0 {
                        blend_pixel_cov(data, (py as usize * pw_usize + px as usize) * 4, color, cov);
                    }
                }
            }
        }
    } else {
        let (p0, p1) = if a.y <= b.y { (a, b) } else { (b, a) };
        let inv_slope = (p1.x - p0.x) / (p1.y - p0.y);
        let iy0 = ((p0.y - pad).floor() as i32).max(0);
        let iy1 = ((p1.y + pad).ceil() as i32).min(ph - 1);
        let band = (pad * (1.0 + inv_slope * inv_slope).sqrt()).ceil() as i32 + 1;
        for py in iy0..=iy1 {
            let cy = py as f32 + 0.5;
            let t_y = ((cy - p0.y) / (p1.y - p0.y)).clamp(0.0, 1.0);
            let x_est = p0.x + t_y * (p1.x - p0.x);
            let ix0 = ((x_est.floor() as i32) - band).max(0);
            let ix1 = ((x_est.ceil() as i32) + band).min(pw - 1);
            let row = py as usize * pw_usize;
            for px in ix0..=ix1 {
                let cx = px as f32 + 0.5;
                let t = (((cx - a.x) * dx + (cy - a.y) * dy) * inv_len2).clamp(0.0, 1.0);
                let nx = a.x + t * dx - cx;
                let ny = a.y + t * dy - cy;
                let d2 = nx * nx + ny * ny;
                if d2 < r_outer2 {
                    let cov = if d2 <= r_inner2 {
                        255
                    } else {
                        ((r_outer - d2.sqrt()).clamp(0.0, 1.0) * 255.0 + 0.5) as u32
                    };
                    if cov > 0 {
                        blend_pixel_cov(data, (row + px as usize) * 4, color, cov);
                    }
                }
            }
        }
    }
}

struct MathStrokeBatch;

impl MathStrokeBatch {
    #[inline]
    fn new() -> Self {
        Self
    }

    #[inline]
    fn push_line(&mut self, pixmap: &mut Pixmap, a: Point, b: Point, color: [u8; 4], width: f32) {
        draw_aa_segment(pixmap, a, b, color, width);
    }

    #[inline]
    fn push_polyline(
        &mut self,
        pixmap: &mut Pixmap,
        pts: &[(f32, f32)],
        color: [u8; 4],
        width: f32,
    ) {
        for win in pts.windows(2) {
            draw_aa_segment(
                pixmap,
                Point::new(win[0].0, win[0].1),
                Point::new(win[1].0, win[1].1),
                color,
                width,
            );
        }
    }

    #[inline]
    fn flush(&mut self, _pixmap: &mut Pixmap, _color: [u8; 4]) {}
}

/// Parsed LaTeX math AST node.
#[derive(Debug, Clone, PartialEq)]
pub enum MathNode {
    Row(Vec<MathNode>),
    Text(String),
    Symbol(String),
    Frac(Box<MathNode>, Box<MathNode>),
    Sqrt {
        index: Option<Box<MathNode>>,
        radicand: Box<MathNode>,
    },
    Script {
        base: Box<MathNode>,
        sub: Option<Box<MathNode>>,
        sup: Option<Box<MathNode>>,
    },
    Accent {
        kind: AccentKind,
        inner: Box<MathNode>,
    },
    Delimited {
        open: char,
        close: char,
        inner: Box<MathNode>,
    },
    Matrix {
        open: char,
        close: char,
        rows: Vec<Vec<MathNode>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccentKind {
    Vec,
    Hat,
    Bar,
    Dot,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MathBoxMetrics {
    pub width: f32,
    pub ascent: f32,
    pub descent: f32,
}

impl MathBoxMetrics {
    pub fn height(self) -> f32 {
        self.ascent + self.descent
    }
}

/// Splits mixed prose + `$...$` / `$$...$$` segments into `(is_math, content)` parts.
pub fn split_math_segments(input: &str) -> Vec<(bool, String)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.contains('$') {
        // Pure raw LaTeX expression without `$` delimiters (e.g., `\frac{a}{b} = c^2`)
        if looks_like_raw_latex(trimmed) {
            return vec![(true, trimmed.to_string())];
        }
        return vec![(false, input.to_string())];
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mut text_start = 0;
    while i < len {
        if bytes[i] == b'$' {
            let is_display = i + 1 < len && bytes[i + 1] == b'$';
            let delim_len = if is_display { 2 } else { 1 };
            let start = i + delim_len;
            let mut end = None;
            let mut j = start;
            while j < len {
                if bytes[j] == b'$' {
                    if !is_display || (j + 1 < len && bytes[j + 1] == b'$') {
                        end = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let Some(close_pos) = end {
                if i > text_start {
                    out.push((false, input[text_start..i].to_string()));
                }
                out.push((true, input[start..close_pos].trim().to_string()));
                i = close_pos + delim_len;
                text_start = i;
                continue;
            }
        }
        i += 1;
    }
    if text_start < len {
        out.push((false, input[text_start..].to_string()));
    }
    out
}

pub fn looks_like_raw_latex(s: &str) -> bool {
    s.contains("\\frac")
        || s.contains("\\sqrt")
        || s.contains("\\sum")
        || s.contains("\\int")
        || s.contains("\\lim")
        || s.contains("\\alpha")
        || s.contains("\\beta")
        || s.contains("\\gamma")
        || s.contains("\\delta")
        || s.contains("\\theta")
        || s.contains("\\lambda")
        || s.contains("\\pi")
        || s.contains("\\sigma")
        || s.contains("\\omega")
        || s.contains("\\vec")
        || s.contains("\\begin{")
}

/// Parses a LaTeX math string into a structured `MathNode` tree.
pub fn parse_latex_math(src: &str) -> MathNode {
    let chars: Vec<char> = src.chars().collect();
    let mut pos = 0;
    parse_seq(&chars, &mut pos, None)
}

fn skip_ws(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && chars[*pos].is_whitespace() {
        *pos += 1;
    }
}

fn parse_seq(chars: &[char], pos: &mut usize, stop: Option<char>) -> MathNode {
    let mut items: Vec<MathNode> = Vec::new();
    while *pos < chars.len() {
        if let Some(st) = stop {
            if chars[*pos] == st {
                *pos += 1;
                break;
            }
        }
        // Check for `\right` ending a `\left...\right` group
        if chars[*pos] == '\\' && starts_with_cmd(chars, *pos, "right") {
            break;
        }
        if chars[*pos] == '\\' && starts_with_cmd(chars, *pos, "end") {
            break;
        }
        if chars[*pos] == '&' || (chars[*pos] == '\\' && *pos + 1 < chars.len() && chars[*pos + 1] == '\\') {
            break;
        }

        if chars[*pos].is_whitespace() {
            *pos += 1;
            continue;
        }

        let Some(atom) = parse_atom(chars, pos) else {
            break;
        };

        // Parse optional chained `_` and `^` scripts on `atom`
        let mut sub: Option<Box<MathNode>> = None;
        let mut sup: Option<Box<MathNode>> = None;
        loop {
            skip_ws(chars, pos);
            if *pos < chars.len() && chars[*pos] == '_' && sub.is_none() {
                *pos += 1;
                skip_ws(chars, pos);
                if let Some(arg) = parse_atom(chars, pos) {
                    sub = Some(Box::new(arg));
                }
            } else if *pos < chars.len() && chars[*pos] == '^' && sup.is_none() {
                *pos += 1;
                skip_ws(chars, pos);
                if let Some(arg) = parse_atom(chars, pos) {
                    sup = Some(Box::new(arg));
                }
            } else {
                break;
            }
        }

        if sub.is_some() || sup.is_some() {
            items.push(MathNode::Script {
                base: Box::new(atom),
                sub,
                sup,
            });
        } else {
            items.push(atom);
        }
    }
    if items.len() == 1 {
        items.pop().unwrap()
    } else {
        MathNode::Row(items)
    }
}

fn starts_with_cmd(chars: &[char], pos: usize, name: &str) -> bool {
    if pos >= chars.len() || chars[pos] != '\\' {
        return false;
    }
    let mut i = pos + 1;
    for expected in name.chars() {
        if i >= chars.len() || chars[i] != expected {
            return false;
        }
        i += 1;
    }
    i >= chars.len() || !chars[i].is_ascii_alphabetic()
}

fn parse_atom(chars: &[char], pos: &mut usize) -> Option<MathNode> {
    skip_ws(chars, pos);
    if *pos >= chars.len() {
        return None;
    }
    let ch = chars[*pos];
    if ch == '{' {
        *pos += 1;
        return Some(parse_seq(chars, pos, Some('}')));
    }
    if ch == '\\' {
        *pos += 1;
        if *pos >= chars.len() {
            return None;
        }
        if !chars[*pos].is_ascii_alphabetic() {
            let sym = chars[*pos];
            *pos += 1;
            return Some(match sym {
                ',' | ';' | ':' | ' ' => MathNode::Text(" ".into()),
                '!' => MathNode::Text(String::new()),
                _ => MathNode::Text(sym.to_string()),
            });
        }
        let start = *pos;
        while *pos < chars.len() && chars[*pos].is_ascii_alphabetic() {
            *pos += 1;
        }
        let cmd: String = chars[start..*pos].iter().collect();
        return Some(parse_command(&cmd, chars, pos));
    }

    // Group contiguous digits/letters into clean tokens, keep operators spaced nicely
    if ch.is_ascii_digit() || ch == '.' {
        let start = *pos;
        while *pos < chars.len() && (chars[*pos].is_ascii_digit() || chars[*pos] == '.') {
            *pos += 1;
        }
        return Some(MathNode::Text(chars[start..*pos].iter().collect()));
    }

    *pos += 1;
    let mapped = match ch {
        '-' => " − ".to_string(),
        '+' => " + ".to_string(),
        '=' => " = ".to_string(),
        '<' => " < ".to_string(),
        '>' => " > ".to_string(),
        ',' => ", ".to_string(),
        ';' => "; ".to_string(),
        _ => ch.to_string(),
    };
    Some(MathNode::Text(mapped))
}

fn parse_command(cmd: &str, chars: &[char], pos: &mut usize) -> MathNode {
    match cmd {
        "frac" | "dfrac" | "tfrac" => {
            let num = parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()));
            let den = parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()));
            MathNode::Frac(Box::new(num), Box::new(den))
        }
        "sqrt" => {
            skip_ws(chars, pos);
            let index = if *pos < chars.len() && chars[*pos] == '[' {
                *pos += 1;
                Some(Box::new(parse_seq(chars, pos, Some(']'))))
            } else {
                None
            };
            let rad = parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()));
            MathNode::Sqrt {
                index,
                radicand: Box::new(rad),
            }
        }
        "vec" => MathNode::Accent {
            kind: AccentKind::Vec,
            inner: Box::new(parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()))),
        },
        "hat" => MathNode::Accent {
            kind: AccentKind::Hat,
            inner: Box::new(parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()))),
        },
        "bar" | "overline" => MathNode::Accent {
            kind: AccentKind::Bar,
            inner: Box::new(parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()))),
        },
        "dot" => MathNode::Accent {
            kind: AccentKind::Dot,
            inner: Box::new(parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()))),
        },
        "text" | "mathrm" | "mathbf" | "mathit" | "operatorname" => {
            skip_ws(chars, pos);
            if *pos < chars.len() && chars[*pos] == '{' {
                let save = *pos;
                *pos += 1;
                let start = *pos;
                let mut depth = 1usize;
                let mut has_backslash = false;
                while *pos < chars.len() && depth > 0 {
                    match chars[*pos] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        '\\' => has_backslash = true,
                        _ => {}
                    }
                    *pos += 1;
                }
                if depth == 0 && !has_backslash {
                    let s: String = chars[start..*pos - 1].iter().collect();
                    return MathNode::Text(s);
                }
                *pos = save;
            }
            parse_atom(chars, pos).unwrap_or_else(|| MathNode::Text(String::new()))
        }
        "left" => {
            skip_ws(chars, pos);
            let open = read_delim_char(chars, pos);
            let inner = parse_seq(chars, pos, None);
            let mut close = ')';
            if *pos < chars.len() && starts_with_cmd(chars, *pos, "right") {
                *pos += 6; // skip `\right`
                skip_ws(chars, pos);
                close = read_delim_char(chars, pos);
            }
            MathNode::Delimited {
                open,
                close,
                inner: Box::new(inner),
            }
        }
        "begin" => {
            let env = match parse_atom(chars, pos) {
                Some(MathNode::Text(s)) => s,
                Some(MathNode::Row(items)) => flatten_text(&MathNode::Row(items)),
                _ => String::new(),
            };
            let (open, close) = match env.trim() {
                "pmatrix" => ('(', ')'),
                "bmatrix" => ('[', ']'),
                "vmatrix" => ('|', '|'),
                "Bmatrix" => ('{', '}'),
                "cases" => ('{', ' '),
                _ => (' ', ' '),
            };
            let mut rows: Vec<Vec<MathNode>> = Vec::new();
            let mut cur_row: Vec<MathNode> = Vec::new();
            while *pos < chars.len() {
                if starts_with_cmd(chars, *pos, "end") {
                    *pos += 4;
                    let _ = parse_atom(chars, pos);
                    break;
                }
                let cell = parse_seq(chars, pos, None);
                cur_row.push(cell);
                if *pos < chars.len() && chars[*pos] == '&' {
                    *pos += 1;
                } else if *pos + 1 < chars.len() && chars[*pos] == '\\' && chars[*pos + 1] == '\\' {
                    *pos += 2;
                    rows.push(std::mem::take(&mut cur_row));
                }
            }
            if !cur_row.is_empty() {
                rows.push(cur_row);
            }
            MathNode::Matrix { open, close, rows }
        }
        _ => MathNode::Symbol(lookup_latex_symbol(cmd)),
    }
}

fn read_delim_char(chars: &[char], pos: &mut usize) -> char {
    if *pos >= chars.len() {
        return ' ';
    }
    if chars[*pos] == '\\' && *pos + 1 < chars.len() {
        *pos += 1;
    }
    let ch = chars[*pos];
    *pos += 1;
    if ch == '.' { ' ' } else { ch }
}

fn flatten_text(node: &MathNode) -> String {
    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => s.clone(),
        MathNode::Row(items) => items.iter().map(flatten_text).collect(),
        _ => String::new(),
    }
}

fn lookup_latex_symbol(cmd: &str) -> String {
    match cmd {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Operators & relations
        "cdot" => "·",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "leq" | "le" => " ≤ ",
        "geq" | "ge" => " ≥ ",
        "neq" | "ne" => " ≠ ",
        "approx" => " ≈ ",
        "equiv" => " ≡ ",
        "propto" => " ∝ ",
        "sim" => " ∼ ",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "oint" => "∮",
        "to" | "rightarrow" => " → ",
        "leftarrow" => " ← ",
        "leftrightarrow" => " ↔ ",
        "Rightarrow" | "implies" => " ⇒ ",
        "Leftrightarrow" | "iff" => " ⇔ ",
        "forall" => "∀",
        "exists" => "∃",
        "in" => " ∈ ",
        "notin" => " ∉ ",
        "subset" => " ⊂ ",
        "subseteq" => " ⊆ ",
        "cup" => " ∪ ",
        "cap" => " ∩ ",
        "emptyset" => "∅",
        "deg" | "circ" => "°",
        "top" => "⊤",
        "ldots" | "cdots" | "dots" => "…",
        "quad" => "  ",
        "qquad" => "    ",
        // Named standard functions
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "ln" | "log" | "exp" | "lim"
        | "det" | "tr" | "max" | "min" | "sup" | "inf" | "arg" | "mod" => return format!("{cmd} "),
        other => return other.to_string(),
    }
    .to_string()
}

#[inline]
fn math_asc_desc(atlas: &FontAtlas, px: f32, handwritten: bool) -> (f32, f32) {
    let (base_asc, base_desc, _) = if handwritten {
        handwritten_line_metrics(atlas, px)
    } else {
        atlas.line_metrics(FontFamilyHint::Serif, px)
    };
    (base_asc.max(px * 0.72), base_desc.abs().max(px * 0.22))
}

#[inline]
fn measure_math_str(atlas: &FontAtlas, s: &str, px: f32, handwritten: bool) -> f32 {
    if handwritten {
        measure_handwritten_text_width(atlas, s, px)
    } else {
        measure_text_width(atlas, FontFamilyHint::Serif, s, px)
    }
}

#[inline]
fn draw_math_str(
    pixmap: &mut Pixmap,
    atlas: &FontAtlas,
    s: &str,
    x: f32,
    baseline_y: f32,
    px: f32,
    color: [u8; 4],
    handwritten: bool,
) {
    let mut pm = pixmap.as_mut();
    if handwritten {
        draw_handwritten_text_rgba(&mut pm, atlas, s, x, baseline_y, px, color);
    } else {
        draw_text_rgba(&mut pm, atlas, FontFamilyHint::Serif, s, x, baseline_y, px, color);
    }
}

/// Measures a `MathNode` at font size `px` using `FontAtlas`.
pub fn measure_math_node(atlas: &FontAtlas, node: &MathNode, px: f32) -> MathBoxMetrics {
    let (asc, desc) = math_asc_desc(atlas, px, false);
    measure_math_node_fast(atlas, node, px, asc, desc, false)
}

fn measure_math_node_fast(
    atlas: &FontAtlas,
    node: &MathNode,
    px: f32,
    asc: f32,
    desc: f32,
    handwritten: bool,
) -> MathBoxMetrics {
    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => {
            let is_big_op = matches!(s.as_str(), "∑" | "∏" | "∫" | "∮");
            if is_big_op {
                let eff_px = px * 1.45;
                let w = measure_math_str(atlas, s, eff_px, handwritten);
                let (a, d) = math_asc_desc(atlas, eff_px, handwritten);
                MathBoxMetrics {
                    width: w,
                    ascent: a,
                    descent: d,
                }
            } else {
                MathBoxMetrics {
                    width: measure_math_str(atlas, s, px, handwritten),
                    ascent: asc,
                    descent: desc,
                }
            }
        }
        MathNode::Row(items) => {
            let mut w = 0.0_f32;
            let mut max_a = asc * 0.8;
            let mut max_d = desc * 0.8;
            for item in items {
                let m = measure_math_node_fast(atlas, item, px, asc, desc, handwritten);
                w += m.width;
                max_a = max_a.max(m.ascent);
                max_d = max_d.max(m.descent);
            }
            MathBoxMetrics {
                width: w,
                ascent: max_a,
                descent: max_d,
            }
        }
        MathNode::Frac(num, den) => {
            let sub_px = (px * 0.82).max(6.0);
            let (sa, sd) = math_asc_desc(atlas, sub_px, handwritten);
            let nm = measure_math_node_fast(atlas, num, sub_px, sa, sd, handwritten);
            let dm = measure_math_node_fast(atlas, den, sub_px, sa, sd, handwritten);
            let pad_x = px * 0.22;
            let axis = px * 0.30;
            let gap = px * 0.14;
            MathBoxMetrics {
                width: nm.width.max(dm.width) + pad_x * 2.0,
                ascent: axis + gap + nm.height(),
                descent: (gap + dm.height() - axis).max(dm.height() * 0.55),
            }
        }
        MathNode::Sqrt { index, radicand } => {
            let rm = measure_math_node_fast(atlas, radicand, px, asc, desc, handwritten);
            let hook_w = px * 0.55;
            let idx_w = index.as_ref().map_or(0.0, |idx| {
                let idx_px = (px * 0.55).max(5.0);
                let (ia, id) = math_asc_desc(atlas, idx_px, handwritten);
                measure_math_node_fast(atlas, idx, idx_px, ia, id, handwritten).width * 0.65
            });
            MathBoxMetrics {
                width: idx_w + hook_w + rm.width + px * 0.16,
                ascent: rm.ascent + px * 0.22,
                descent: rm.descent,
            }
        }
        MathNode::Script { base, sub, sup } => {
            let bm = measure_math_node_fast(atlas, base, px, asc, desc, handwritten);
            let spx = (px * 0.68).max(5.5);
            let (sa, sd) = if sub.is_some() || sup.is_some() {
                math_asc_desc(atlas, spx, handwritten)
            } else {
                (asc, desc)
            };
            let subm = sub
                .as_ref()
                .map(|n| measure_math_node_fast(atlas, n, spx, sa, sd, handwritten));
            let supm = sup
                .as_ref()
                .map(|n| measure_math_node_fast(atlas, n, spx, sa, sd, handwritten));
            let sw = subm
                .map_or(0.0, |m| m.width)
                .max(supm.map_or(0.0, |m| m.width));
            let mut a = bm.ascent;
            let mut d = bm.descent;
            if let Some(sm) = supm {
                a = a.max(bm.ascent * 0.55 + sm.height());
            }
            if let Some(sm) = subm {
                d = d.max(bm.descent + sm.height() * 0.55);
            }
            let trail = if sub.is_some() || sup.is_some() {
                px * 0.22
            } else {
                0.0
            };
            MathBoxMetrics {
                width: bm.width + sw + trail,
                ascent: a,
                descent: d,
            }
        }
        MathNode::Accent { inner, .. } => {
            let im = measure_math_node_fast(atlas, inner, px, asc, desc, handwritten);
            MathBoxMetrics {
                width: im.width.max(px * 0.45),
                ascent: im.ascent + px * 0.28,
                descent: im.descent,
            }
        }
        MathNode::Delimited { open, close, inner } => {
            let im = measure_math_node_fast(atlas, inner, px, asc, desc, handwritten);
            let dw = if *open != ' ' { px * 0.35 } else { 0.0 }
                + if *close != ' ' { px * 0.35 } else { 0.0 };
            MathBoxMetrics {
                width: im.width + dw + px * 0.12,
                ascent: im.ascent + px * 0.08,
                descent: im.descent + px * 0.08,
            }
        }
        MathNode::Matrix { open, close, rows } => {
            let cell_px = (px * 0.84).max(6.0);
            let (ca, cd) = math_asc_desc(atlas, cell_px, handwritten);
            let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut col_w_stack = [0.0_f32; 16];
            let mut col_w_heap = Vec::new();
            let col_w: &mut [f32] = if ncols <= 16 {
                &mut col_w_stack[..ncols]
            } else {
                col_w_heap.resize(ncols, 0.0);
                &mut col_w_heap
            };
            let mut total_h = 0.0_f32;
            let col_gap = px * 0.5;
            let row_gap = px * 0.25;
            for row in rows {
                let mut rh = cell_px;
                for (c, cell) in row.iter().enumerate() {
                    let cm = measure_math_node_fast(atlas, cell, cell_px, ca, cd, handwritten);
                    col_w[c] = col_w[c].max(cm.width);
                    rh = rh.max(cm.height());
                }
                total_h += rh;
            }
            if rows.len() > 1 {
                total_h += row_gap * (rows.len() - 1) as f32;
            }
            let inner_w: f32 =
                col_w.iter().sum::<f32>() + col_gap * ncols.saturating_sub(1) as f32;
            let delim_pad = px * 0.16;
            let dw = if *open != ' ' { px * 0.42 + delim_pad } else { 0.0 }
                + if *close != ' ' { px * 0.42 + delim_pad } else { 0.0 };
            let half = total_h * 0.5;
            let axis = px * 0.30;
            MathBoxMetrics {
                width: inner_w + dw + px * 0.24,
                ascent: half + axis,
                descent: (half - axis).max(px * 0.2),
            }
        }
    }
}

/// Single-pass bottom-up measurement of `node` into `arena`, recording every subtree's metrics
/// and matrix cell dimensions so `draw_measured_node` is strictly `O(N)` with zero re-measurement.
fn measure_into_arena(
    atlas: &FontAtlas,
    node: &MathNode,
    px: f32,
    asc: f32,
    desc: f32,
    handwritten: bool,
    arena: &mut MathLayoutArena,
) -> MathBoxMetrics {
    let my_idx = arena.nodes.len();
    arena.nodes.push(MeasuredNodeEntry::default());

    let metrics = match node {
        MathNode::Text(s) | MathNode::Symbol(s) => {
            let is_big_op = matches!(s.as_str(), "∑" | "∏" | "∫" | "∮");
            if is_big_op {
                let eff_px = px * 1.45;
                let w = measure_math_str(atlas, s, eff_px, handwritten);
                let (a, d) = math_asc_desc(atlas, eff_px, handwritten);
                MathBoxMetrics {
                    width: w,
                    ascent: a,
                    descent: d,
                }
            } else {
                MathBoxMetrics {
                    width: measure_math_str(atlas, s, px, handwritten),
                    ascent: asc,
                    descent: desc,
                }
            }
        }
        MathNode::Row(items) => {
            let mut w = 0.0_f32;
            let mut max_a = asc * 0.8;
            let mut max_d = desc * 0.8;
            for item in items {
                let m = measure_into_arena(atlas, item, px, asc, desc, handwritten, arena);
                w += m.width;
                max_a = max_a.max(m.ascent);
                max_d = max_d.max(m.descent);
            }
            MathBoxMetrics {
                width: w,
                ascent: max_a,
                descent: max_d,
            }
        }
        MathNode::Frac(num, den) => {
            let sub_px = (px * 0.82).max(6.0);
            let (sa, sd) = math_asc_desc(atlas, sub_px, handwritten);
            let nm = measure_into_arena(atlas, num, sub_px, sa, sd, handwritten, arena);
            let dm = measure_into_arena(atlas, den, sub_px, sa, sd, handwritten, arena);
            let pad_x = px * 0.22;
            let axis = px * 0.30;
            let gap = px * 0.14;
            MathBoxMetrics {
                width: nm.width.max(dm.width) + pad_x * 2.0,
                ascent: axis + gap + nm.height(),
                descent: (gap + dm.height() - axis).max(dm.height() * 0.55),
            }
        }
        MathNode::Sqrt { index, radicand } => {
            let idx_w = if let Some(idx) = index {
                let idx_px = (px * 0.55).max(5.0);
                let (ia, id) = math_asc_desc(atlas, idx_px, handwritten);
                measure_into_arena(atlas, idx, idx_px, ia, id, handwritten, arena).width * 0.65
            } else {
                0.0
            };
            let rm = measure_into_arena(atlas, radicand, px, asc, desc, handwritten, arena);
            let hook_w = px * 0.55;
            MathBoxMetrics {
                width: idx_w + hook_w + rm.width + px * 0.16,
                ascent: rm.ascent + px * 0.22,
                descent: rm.descent,
            }
        }
        MathNode::Script { base, sub, sup } => {
            let bm = measure_into_arena(atlas, base, px, asc, desc, handwritten, arena);
            let spx = (px * 0.68).max(5.5);
            let (sa, sd) = if sub.is_some() || sup.is_some() {
                math_asc_desc(atlas, spx, handwritten)
            } else {
                (asc, desc)
            };
            // Preorder: base, then sup, then sub (matches draw_measured_node order!)
            let supm = sup
                .as_ref()
                .map(|n| measure_into_arena(atlas, n, spx, sa, sd, handwritten, arena));
            let subm = sub
                .as_ref()
                .map(|n| measure_into_arena(atlas, n, spx, sa, sd, handwritten, arena));
            let sw = subm
                .map_or(0.0, |m| m.width)
                .max(supm.map_or(0.0, |m| m.width));
            let mut a = bm.ascent;
            let mut d = bm.descent;
            if let Some(sm) = supm {
                a = a.max(bm.ascent * 0.55 + sm.height());
            }
            if let Some(sm) = subm {
                d = d.max(bm.descent + sm.height() * 0.55);
            }
            let trail = if sub.is_some() || sup.is_some() {
                px * 0.22
            } else {
                0.0
            };
            MathBoxMetrics {
                width: bm.width + sw + trail,
                ascent: a,
                descent: d,
            }
        }
        MathNode::Accent { inner, .. } => {
            let im = measure_into_arena(atlas, inner, px, asc, desc, handwritten, arena);
            MathBoxMetrics {
                width: im.width.max(px * 0.45),
                ascent: im.ascent + px * 0.28,
                descent: im.descent,
            }
        }
        MathNode::Delimited { open, close, inner } => {
            let im = measure_into_arena(atlas, inner, px, asc, desc, handwritten, arena);
            let dw = if *open != ' ' { px * 0.35 } else { 0.0 }
                + if *close != ' ' { px * 0.35 } else { 0.0 };
            MathBoxMetrics {
                width: im.width + dw + px * 0.12,
                ascent: im.ascent + px * 0.08,
                descent: im.descent + px * 0.08,
            }
        }
        MathNode::Matrix { open, close, rows } => {
            let mat_idx = arena.matrices.len();
            arena.matrices.push(MeasuredMatrixLayout::default());

            let cell_px = (px * 0.84).max(6.0);
            let (ca, cd) = math_asc_desc(atlas, cell_px, handwritten);
            let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
            let nrows = rows.len();

            let mut col_w_stack = [0.0_f32; 16];
            let mut col_w_heap = Vec::new();
            let col_w: &mut [f32] = if ncols <= 16 {
                &mut col_w_stack[..ncols]
            } else {
                col_w_heap.resize(ncols, 0.0);
                &mut col_w_heap
            };

            let mut row_m_stack = [(0.0_f32, 0.0_f32); 16];
            let mut row_m_heap = Vec::new();
            let row_m: &mut [(f32, f32)] = if nrows <= 16 {
                &mut row_m_stack[..nrows]
            } else {
                row_m_heap.resize(nrows, (0.0, 0.0));
                &mut row_m_heap
            };

            let col_gap = px * 0.5;
            let row_gap = px * 0.25;
            let mut total_h = 0.0_f32;
            for (r_idx, row) in rows.iter().enumerate() {
                let mut max_a = cell_px * 0.72;
                let mut max_d = cell_px * 0.25;
                for (c, cell) in row.iter().enumerate() {
                    let cm = measure_into_arena(atlas, cell, cell_px, ca, cd, handwritten, arena);
                    col_w[c] = col_w[c].max(cm.width);
                    max_a = max_a.max(cm.ascent);
                    max_d = max_d.max(cm.descent);
                }
                row_m[r_idx] = (max_a, max_d);
                total_h += max_a + max_d;
            }
            if nrows > 1 {
                total_h += row_gap * (nrows - 1) as f32;
            }

            let col_start = arena.floats.len() as u32;
            arena.floats.extend_from_slice(col_w);
            let col_end = arena.floats.len() as u32;

            let row_start = arena.pairs.len() as u32;
            arena.pairs.extend_from_slice(row_m);
            let row_end = arena.pairs.len() as u32;

            arena.matrices[mat_idx] = MeasuredMatrixLayout {
                col_start,
                col_end,
                row_start,
                row_end,
                total_h,
            };

            let inner_w: f32 =
                col_w.iter().sum::<f32>() + col_gap * ncols.saturating_sub(1) as f32;
            let delim_pad = px * 0.16;
            let dw = if *open != ' ' { px * 0.42 + delim_pad } else { 0.0 }
                + if *close != ' ' { px * 0.42 + delim_pad } else { 0.0 };
            let half = total_h * 0.5;
            let axis = px * 0.30;
            MathBoxMetrics {
                width: inner_w + dw + px * 0.24,
                ascent: half + axis,
                descent: (half - axis).max(px * 0.2),
            }
        }
    };

    let subtree_len = (arena.nodes.len() - my_idx) as u32;
    arena.nodes[my_idx] = MeasuredNodeEntry {
        metrics,
        subtree_len,
    };
    metrics
}

/// Renders a `MathNode` onto `pixmap` with its math baseline at `(x, baseline_y)`.
pub fn draw_math_node(
    pixmap: &mut Pixmap,
    atlas: &FontAtlas,
    node: &MathNode,
    x: f32,
    baseline_y: f32,
    px: f32,
    color: [u8; 4],
) {
    MATH_ARENA.with(|cell| {
        let mut arena = cell.borrow_mut();
        arena.clear();
        let (asc, desc) = math_asc_desc(atlas, px, false);
        measure_into_arena(atlas, node, px, asc, desc, false, &mut arena);
        let mut cursor = 0usize;
        let mut mat_cursor = 0usize;
        let mut strokes = MathStrokeBatch::new();
        draw_measured_node(
            pixmap,
            atlas,
            node,
            x,
            baseline_y,
            px,
            color,
            false,
            &arena,
            &mut cursor,
            &mut mat_cursor,
            &mut strokes,
        );
        strokes.flush(pixmap, color);
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_measured_node(
    pixmap: &mut Pixmap,
    atlas: &FontAtlas,
    node: &MathNode,
    x: f32,
    baseline_y: f32,
    px: f32,
    color: [u8; 4],
    handwritten: bool,
    arena: &MathLayoutArena,
    cursor: &mut usize,
    mat_cursor: &mut usize,
    strokes: &mut MathStrokeBatch,
) {
    *cursor += 1;
    let sw = if handwritten {
        (px * 0.082).clamp(1.1, 3.0)
    } else {
        (px * 0.068).clamp(0.9, 2.6)
    };

    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => {
            let is_big_op = matches!(s.as_str(), "∑" | "∏" | "∫" | "∮");
            let eff_px = if is_big_op { px * 1.45 } else { px };
            draw_math_str(pixmap, atlas, s, x, baseline_y, eff_px, color, handwritten);
        }
        MathNode::Row(items) => {
            let mut cx = x;
            for item in items {
                let m = arena.nodes[*cursor].metrics;
                draw_measured_node(
                    pixmap,
                    atlas,
                    item,
                    cx,
                    baseline_y,
                    px,
                    color,
                    handwritten,
                    arena,
                    cursor,
                    mat_cursor,
                    strokes,
                );
                cx += m.width;
            }
        }
        MathNode::Frac(num, den) => {
            let sub_px = (px * 0.82).max(6.0);
            let num_idx = *cursor;
            let num_entry = arena.nodes[num_idx];
            let nm = num_entry.metrics;
            let den_idx = num_idx + num_entry.subtree_len as usize;
            let dm = arena.nodes[den_idx].metrics;

            let pad_x = px * 0.22;
            let w = nm.width.max(dm.width) + pad_x * 2.0;
            let axis_y = baseline_y - px * 0.30;
            let gap = px * 0.14;
            // Fraction bar
            strokes.push_line(
                pixmap,
                Point::new(x + pad_x * 0.4, axis_y),
                Point::new(x + w - pad_x * 0.4, axis_y),
                color,
                sw,
            );
            // Numerator centered above bar
            let nx = x + (w - nm.width) * 0.5;
            let ny = axis_y - gap - nm.descent;
            draw_measured_node(
                pixmap,
                atlas,
                num,
                nx,
                ny,
                sub_px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
            // Denominator centered below bar
            let dx = x + (w - dm.width) * 0.5;
            let dy = axis_y + gap + dm.ascent;
            draw_measured_node(
                pixmap,
                atlas,
                den,
                dx,
                dy,
                sub_px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
        }
        MathNode::Sqrt { index, radicand } => {
            let hook_w = px * 0.55;
            let idx_px = (px * 0.55).max(5.0);
            let (idx_w, rm) = if index.is_some() {
                let idx_entry = arena.nodes[*cursor];
                let rad_idx = *cursor + idx_entry.subtree_len as usize;
                (idx_entry.metrics.width * 0.65, arena.nodes[rad_idx].metrics)
            } else {
                (0.0, arena.nodes[*cursor].metrics)
            };
            let rx = x + idx_w + hook_w;
            let top_y = baseline_y - rm.ascent - px * 0.14;
            let bot_y = baseline_y + rm.descent * 0.4;
            if let Some(idx) = index {
                draw_measured_node(
                    pixmap,
                    atlas,
                    idx,
                    x,
                    top_y + px * 0.45,
                    idx_px,
                    color,
                    handwritten,
                    arena,
                    cursor,
                    mat_cursor,
                    strokes,
                );
            }
            // Crisp radical checkmark + vinculum overbar
            let pts = [
                (x + idx_w + hook_w * 0.05, baseline_y - px * 0.22),
                (x + idx_w + hook_w * 0.22, baseline_y - px * 0.28),
                (x + idx_w + hook_w * 0.46, bot_y),
                (rx - px * 0.06, top_y),
                (rx + rm.width + px * 0.10, top_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
            draw_measured_node(
                pixmap,
                atlas,
                radicand,
                rx,
                baseline_y,
                px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
        }
        MathNode::Script { base, sub, sup } => {
            let bm = arena.nodes[*cursor].metrics;
            draw_measured_node(
                pixmap,
                atlas,
                base,
                x,
                baseline_y,
                px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
            let spx = (px * 0.68).max(5.5);
            let sx = x + bm.width + px * 0.04;
            if let Some(sup_node) = sup {
                let sm = arena.nodes[*cursor].metrics;
                let sy = baseline_y - bm.ascent * 0.55 - sm.descent;
                draw_measured_node(
                    pixmap,
                    atlas,
                    sup_node,
                    sx,
                    sy,
                    spx,
                    color,
                    handwritten,
                    arena,
                    cursor,
                    mat_cursor,
                    strokes,
                );
            }
            if let Some(sub_node) = sub {
                let sm = arena.nodes[*cursor].metrics;
                let sy = baseline_y + sm.ascent * 0.45;
                draw_measured_node(
                    pixmap,
                    atlas,
                    sub_node,
                    sx,
                    sy,
                    spx,
                    color,
                    handwritten,
                    arena,
                    cursor,
                    mat_cursor,
                    strokes,
                );
            }
        }
        MathNode::Accent { kind, inner } => {
            let im = arena.nodes[*cursor].metrics;
            draw_measured_node(
                pixmap,
                atlas,
                inner,
                x,
                baseline_y,
                px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
            let ay = baseline_y - im.ascent - px * 0.12;
            let x0 = x + px * 0.04;
            let x1 = (x + im.width - px * 0.04).max(x0 + px * 0.35);
            match kind {
                AccentKind::Bar => {
                    strokes.push_line(pixmap, Point::new(x0, ay), Point::new(x1, ay), color, sw);
                }
                AccentKind::Vec => {
                    strokes.push_line(pixmap, Point::new(x0, ay), Point::new(x1, ay), color, sw);
                    let ah = px * 0.14;
                    strokes.push_polyline(
                        pixmap,
                        &[(x1 - ah, ay - ah * 0.6), (x1, ay), (x1 - ah, ay + ah * 0.6)],
                        color,
                        sw,
                    );
                }
                AccentKind::Hat => {
                    let mid = (x0 + x1) * 0.5;
                    let ah = px * 0.16;
                    strokes.push_polyline(
                        pixmap,
                        &[(x0, ay + ah * 0.4), (mid, ay - ah), (x1, ay + ah * 0.4)],
                        color,
                        sw,
                    );
                }
                AccentKind::Dot => {
                    let mid = (x0 + x1) * 0.5;
                    strokes.push_line(
                        pixmap,
                        Point::new(mid - sw * 0.6, ay),
                        Point::new(mid + sw * 0.6, ay),
                        color,
                        sw * 1.4,
                    );
                }
            }
        }
        MathNode::Delimited { open, close, inner } => {
            let im = arena.nodes[*cursor].metrics;
            let top_y = baseline_y - im.ascent - px * 0.05;
            let bot_y = baseline_y + im.descent + px * 0.05;
            let mut cx = x;
            if *open != ' ' {
                push_tall_delim(strokes, pixmap, *open, cx, top_y, bot_y, px * 0.35, color, sw);
                cx += px * 0.40;
            }
            draw_measured_node(
                pixmap,
                atlas,
                inner,
                cx,
                baseline_y,
                px,
                color,
                handwritten,
                arena,
                cursor,
                mat_cursor,
                strokes,
            );
            cx += im.width + px * 0.06;
            if *close != ' ' {
                push_tall_delim(strokes, pixmap, *close, cx, top_y, bot_y, px * 0.35, color, sw);
            }
        }
        MathNode::Matrix { open, close, rows } => {
            let mat = arena.matrices[*mat_cursor];
            *mat_cursor += 1;
            let col_w = &arena.floats[mat.col_start as usize..mat.col_end as usize];
            let row_m = &arena.pairs[mat.row_start as usize..mat.row_end as usize];
            let ncols = col_w.len();
            let cell_px = (px * 0.84).max(6.0);
            let col_gap = px * 0.5;
            let row_gap = px * 0.25;
            let axis_y = baseline_y - px * 0.30;
            let top_y = axis_y - mat.total_h * 0.5;
            let bot_y = axis_y + mat.total_h * 0.5;

            let delim_pad = px * 0.16;
            let mut cx = x;
            if *open != ' ' {
                push_tall_delim(strokes, pixmap, *open, cx, top_y, bot_y, px * 0.40, color, sw);
                cx += px * 0.44 + delim_pad;
            }
            let inner_x0 = cx;
            let mut cur_y = top_y;
            for (r_idx, row) in rows.iter().enumerate() {
                let (ra, rd) = row_m[r_idx];
                let row_bl = cur_y + ra;
                let mut cell_x = inner_x0;
                for (c, cell) in row.iter().enumerate() {
                    let cm = arena.nodes[*cursor].metrics;
                    draw_measured_node(
                        pixmap,
                        atlas,
                        cell,
                        cell_x + (col_w[c] - cm.width) * 0.5,
                        row_bl,
                        cell_px,
                        color,
                        handwritten,
                        arena,
                        cursor,
                        mat_cursor,
                        strokes,
                    );
                    cell_x += col_w[c] + col_gap;
                }
                cur_y += ra + rd + row_gap;
            }
            let inner_w: f32 =
                col_w.iter().sum::<f32>() + col_gap * ncols.saturating_sub(1) as f32;
            if *close != ' ' {
                push_tall_delim(
                    strokes,
                    pixmap,
                    *close,
                    inner_x0 + inner_w + delim_pad,
                    top_y,
                    bot_y,
                    px * 0.40,
                    color,
                    sw,
                );
            }
        }
    }
}

fn measure_doc_fit_dims(
    atlas: &FontAtlas,
    parsed: &[Vec<ParsedSegment>],
    px: f32,
    handwritten: bool,
) -> (f32, f32) {
    let (asc, desc) = math_asc_desc(atlas, px, handwritten);
    let mut max_line_w = 0.0_f32;
    let mut total_h = 0.0_f32;
    for segs in parsed {
        let mut lw = 0.0_f32;
        let mut lh = px * 1.1;
        for seg in segs {
            match seg {
                ParsedSegment::Math(node) => {
                    let m = measure_math_node_fast(atlas, node, px, asc, desc, handwritten);
                    lw += m.width;
                    lh = lh.max(m.height());
                }
                ParsedSegment::Prose(txt) => {
                    lw += if handwritten {
                        measure_handwritten_text_width(atlas, txt, px * 0.94)
                    } else {
                        measure_text_width(atlas, FontFamilyHint::Sans, txt, px * 0.92)
                    };
                }
            }
        }
        max_line_w = max_line_w.max(lw);
        total_h += lh + px * 0.25;
    }
    (max_line_w, total_h)
}

fn measure_doc_into_arena(
    atlas: &FontAtlas,
    parsed: &[Vec<ParsedSegment>],
    px: f32,
    handwritten: bool,
    arena: &mut MathLayoutArena,
) -> (f32, f32, f32) {
    arena.clear();
    let (asc, desc) = math_asc_desc(atlas, px, handwritten);
    let mut max_line_w = 0.0_f32;
    let mut fit_total_h = 0.0_f32;
    let mut render_total_h = 0.0_f32;

    for segs in parsed {
        let mut lw = 0.0_f32;
        let mut lh = px * 1.1;
        let mut max_a = px * 0.75;
        let mut max_d = px * 0.25;
        for seg in segs {
            match seg {
                ParsedSegment::Math(node) => {
                    let m = measure_into_arena(atlas, node, px, asc, desc, handwritten, arena);
                    lw += m.width;
                    lh = lh.max(m.height());
                    max_a = max_a.max(m.ascent);
                    max_d = max_d.max(m.descent);
                }
                ParsedSegment::Prose(txt) => {
                    let tw = if handwritten {
                        measure_handwritten_text_width(atlas, txt, px * 0.94)
                    } else {
                        measure_text_width(atlas, FontFamilyHint::Sans, txt, px * 0.92)
                    };
                    arena.prose_widths.push(tw);
                    lw += tw;
                }
            }
        }
        arena.line_dims.push((lw, max_a, max_d));
        max_line_w = max_line_w.max(lw);
        fit_total_h += lh + px * 0.25;
        render_total_h += max_a + max_d + px * 0.22;
    }

    (max_line_w, fit_total_h, render_total_h)
}

/// Renders a math-containing field's text inside `rect`, automatically choosing a **larger,
/// easy-to-read display font size** when rendering inside a spacious math box (while raw LaTeX
/// editing stays at a compact editing font size!).
#[allow(clippy::too_many_arguments)]
pub fn draw_latex_field_rendered(
    pixmap: &mut Pixmap,
    atlas: &FontAtlas,
    value: &str,
    rect: Rect,
    pad_x: f32,
    base_px: f32,
    min_px: f32,
    color: [u8; 4],
) {
    draw_latex_field_rendered_styled(pixmap, atlas, value, rect, pad_x, base_px, min_px, color, false);
}

/// Renders a math-containing field's text inside `rect` using either formal LaTeX typography
/// (`handwritten = false`) or bundled handwritten math typography (`handwritten = true`,
/// using `Excalifont` + round-capped fraction/radical/integral layout).
#[allow(clippy::too_many_arguments)]
pub fn draw_latex_field_rendered_styled(
    pixmap: &mut Pixmap,
    atlas: &FontAtlas,
    value: &str,
    rect: Rect,
    pad_x: f32,
    base_px: f32,
    min_px: f32,
    color: [u8; 4],
    handwritten: bool,
) {
    let avail_w = (rect.w - pad_x * 2.0).max(8.0);
    let avail_h = (rect.h - 6.0).max(8.0);

    let layout_key = LayoutCacheKey {
        serif_font_ptr: if handwritten {
            handwritten_font_cache_ptr()
        } else {
            atlas
                .font(FontFamilyHint::Serif)
                .map_or(0, |f| f as *const _ as usize)
        },
        sans_font_ptr: atlas
            .font(FontFamilyHint::Sans)
            .map_or(0, |f| f as *const _ as usize),
        avail_w_q: (avail_w * 10.0).round() as i32,
        avail_h_q: (avail_h * 10.0).round() as i32,
        base_px_q: (base_px * 10.0).round() as i32,
        min_px_q: (min_px * 10.0).round() as i32,
        handwritten,
    };

    MATH_LAYOUT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.tick = cache.tick.wrapping_add(1);
        let cur_tick = cache.tick;

        let slot_idx = cache
            .entries
            .iter()
            .position(|e| e.key == layout_key && e.raw_value == value);

        let idx = if let Some(hit_idx) = slot_idx {
            cache.entries[hit_idx].last_used = cur_tick;
            hit_idx
        } else {
            let parsed_doc = get_parsed_latex_doc(value);
            if parsed_doc.lines.is_empty() {
                return;
            }
            let target_max_px = if rect.h >= base_px * 2.4 {
                (base_px * 1.65)
                    .min((avail_h / parsed_doc.lines.len() as f32) * 0.52)
                    .max(base_px * 1.15)
            } else {
                (base_px * 1.15).min(avail_h * 0.72).max(min_px)
            };

            let dst_idx = if cache.entries.len() < MATH_LAYOUT_CACHE_CAP {
                cache.entries.push(CachedMathLayout {
                    raw_value: value.to_string(),
                    parsed: parsed_doc,
                    key: layout_key,
                    px: 0.0,
                    total_h: 0.0,
                    arena: MathLayoutArena::default(),
                    last_used: cur_tick,
                });
                cache.entries.len() - 1
            } else {
                let oldest = cache
                    .entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                cache.entries[oldest].raw_value.clear();
                cache.entries[oldest].raw_value.push_str(value);
                cache.entries[oldest].parsed = parsed_doc;
                cache.entries[oldest].key = layout_key;
                cache.entries[oldest].last_used = cur_tick;
                oldest
            };

            let slot = &mut cache.entries[dst_idx];
            let parsed = &slot.parsed.lines;
            // Fast path: try `target_max_px` directly into the arena so if it fits (common case),
            // we draw in a single `O(N)` measurement pass with zero extra passes!
            let mut px = target_max_px.max(min_px);
            let (max_w, fit_h, mut total_h) =
                measure_doc_into_arena(atlas, parsed, px, handwritten, &mut slot.arena);
            if (max_w > avail_w || fit_h > avail_h) && px > min_px {
                // Binary search largest font size in `[min_px, px]` that fits cleanly inside `rect`.
                let mut lo = min_px;
                let mut hi = px;
                let mut best = min_px;
                for _ in 0..6 {
                    let mid = (lo + hi) * 0.5;
                    let (w, h) = measure_doc_fit_dims(atlas, parsed, mid, handwritten);
                    if w <= avail_w && h <= avail_h {
                        best = mid;
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                px = best;
                let (_, _, rh) =
                    measure_doc_into_arena(atlas, parsed, px, handwritten, &mut slot.arena);
                total_h = rh;
            }
            slot.px = px;
            slot.total_h = total_h;
            dst_idx
        };

        let entry = &cache.entries[idx];
        let parsed = &entry.parsed.lines;
        let px = entry.px;
        let total_h = entry.total_h;
        let arena = &entry.arena;

        let mut cur_y = if rect.h >= total_h {
            rect.y + (rect.h - total_h) * 0.5
                + if handwritten && parsed.len() == 1 {
                    px * 0.08
                } else {
                    0.0
                }
        } else {
            rect.y + 2.0
        };

        let mut node_cursor = 0usize;
        let mut mat_cursor = 0usize;
        let mut prose_cursor = 0usize;
        let mut strokes = MathStrokeBatch::new();

        for (line_idx, segs) in parsed.iter().enumerate() {
            let (lw, la, ld) = arena.line_dims[line_idx];
            let baseline_y = cur_y + la;
            if baseline_y - la > rect.bottom() {
                break;
            }
            // Center pure math display lines in spacious boxes; left-align handwritten inline answers & mixed prose
            let pure_math = segs.len() == 1 && matches!(segs[0], ParsedSegment::Math(_));
            let mut cx = if pure_math && !handwritten && rect.h >= px * 2.0 && lw < avail_w {
                rect.x + pad_x + (avail_w - lw) * 0.5
            } else {
                rect.x + pad_x
            };
            for seg in segs {
                match seg {
                    ParsedSegment::Math(node) => {
                        let m = arena.nodes[node_cursor].metrics;
                        draw_measured_node(
                            pixmap,
                            atlas,
                            node,
                            cx,
                            baseline_y,
                            px,
                            color,
                            handwritten,
                            arena,
                            &mut node_cursor,
                            &mut mat_cursor,
                            &mut strokes,
                        );
                        cx += m.width;
                    }
                    ParsedSegment::Prose(txt) => {
                        let tw = arena.prose_widths[prose_cursor];
                        prose_cursor += 1;
                        let mut pm = pixmap.as_mut();
                        if handwritten {
                            draw_handwritten_text_rgba(
                                &mut pm,
                                atlas,
                                txt,
                                cx,
                                baseline_y,
                                px * 0.94,
                                color,
                            );
                        } else {
                            draw_text_rgba(
                                &mut pm,
                                atlas,
                                FontFamilyHint::Sans,
                                txt,
                                cx,
                                baseline_y,
                                px * 0.92,
                                color,
                            );
                        }
                        cx += tw;
                    }
                }
            }
            cur_y += la + ld + px * 0.22;
        }
        strokes.flush(pixmap, color);
    });
}

/// Converts a LaTeX math string to a readable Unicode fallback string for standard PDF text export.
pub fn latex_to_readable_unicode(src: &str) -> String {
    let segs = split_math_segments(src);
    let mut out = String::new();
    for (is_m, s) in segs {
        if is_m {
            let node = parse_latex_math(&s);
            write_node_unicode(&node, &mut out);
        } else {
            out.push_str(&s);
        }
    }
    out
}

fn write_node_unicode(node: &MathNode, out: &mut String) {
    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => out.push_str(s),
        MathNode::Row(items) => {
            for item in items {
                write_node_unicode(item, out);
            }
        }
        MathNode::Frac(n, d) => {
            out.push('(');
            write_node_unicode(n, out);
            out.push_str(")/(");
            write_node_unicode(d, out);
            out.push(')');
        }
        MathNode::Sqrt { index, radicand } => {
            if let Some(idx) = index {
                write_node_unicode(idx, out);
            }
            out.push_str("sqrt(");
            write_node_unicode(radicand, out);
            out.push(')');
        }
        MathNode::Script { base, sub, sup } => {
            write_node_unicode(base, out);
            if let Some(s) = sub {
                out.push('_');
                write_node_unicode(s, out);
            }
            if let Some(s) = sup {
                out.push('^');
                write_node_unicode(s, out);
            }
        }
        MathNode::Accent { inner, .. } => write_node_unicode(inner, out),
        MathNode::Delimited { open, close, inner } => {
            if *open != ' ' {
                out.push(*open);
            }
            write_node_unicode(inner, out);
            if *close != ' ' {
                out.push(*close);
            }
        }
        MathNode::Matrix { open, close, rows } => {
            if *open != ' ' {
                out.push(*open);
            }
            for (r, row) in rows.iter().enumerate() {
                if r > 0 {
                    out.push_str("; ");
                }
                for (c, cell) in row.iter().enumerate() {
                    if c > 0 {
                        out.push_str(", ");
                    }
                    write_node_unicode(cell, out);
                }
            }
            if *close != ' ' {
                out.push(*close);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_tall_delim(
    strokes: &mut MathStrokeBatch,
    pixmap: &mut Pixmap,
    ch: char,
    x: f32,
    top_y: f32,
    bot_y: f32,
    w: f32,
    color: [u8; 4],
    sw: f32,
) {
    let mid_y = (top_y + bot_y) * 0.5;
    match ch {
        '(' => {
            let pts = [
                (x + w * 0.85, top_y),
                (x + w * 0.25, top_y + (bot_y - top_y) * 0.25),
                (x + w * 0.15, mid_y),
                (x + w * 0.25, bot_y - (bot_y - top_y) * 0.25),
                (x + w * 0.85, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        ')' => {
            let pts = [
                (x + w * 0.15, top_y),
                (x + w * 0.75, top_y + (bot_y - top_y) * 0.25),
                (x + w * 0.85, mid_y),
                (x + w * 0.75, bot_y - (bot_y - top_y) * 0.25),
                (x + w * 0.15, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        '[' => {
            let pts = [
                (x + w * 0.85, top_y),
                (x + w * 0.2, top_y),
                (x + w * 0.2, bot_y),
                (x + w * 0.85, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        ']' => {
            let pts = [
                (x + w * 0.15, top_y),
                (x + w * 0.8, top_y),
                (x + w * 0.8, bot_y),
                (x + w * 0.15, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        '|' => {
            strokes.push_line(
                pixmap,
                Point::new(x + w * 0.5, top_y),
                Point::new(x + w * 0.5, bot_y),
                color,
                sw,
            );
        }
        '{' => {
            let h = bot_y - top_y;
            let pts = [
                (x + w * 0.88, top_y),
                (x + w * 0.52, top_y + h * 0.08),
                (x + w * 0.52, mid_y - h * 0.08),
                (x + w * 0.14, mid_y),
                (x + w * 0.52, mid_y + h * 0.08),
                (x + w * 0.52, bot_y - h * 0.08),
                (x + w * 0.88, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        '}' => {
            let h = bot_y - top_y;
            let pts = [
                (x + w * 0.12, top_y),
                (x + w * 0.48, top_y + h * 0.08),
                (x + w * 0.48, mid_y - h * 0.08),
                (x + w * 0.86, mid_y),
                (x + w * 0.48, mid_y + h * 0.08),
                (x + w * 0.48, bot_y - h * 0.08),
                (x + w * 0.12, bot_y),
            ];
            strokes.push_polyline(pixmap, &pts, color, sw);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_renders_latex_fractions_roots_scripts_and_matrices() {
        let ast = parse_latex_math(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}");
        assert!(matches!(ast, MathNode::Frac(_, _)));

        let atlas = FontAtlas::empty_fallback();
        let m = measure_math_node(&atlas, &ast, 18.0);
        assert!(m.width > 20.0 && m.height() > 20.0);

        let mut pm = Pixmap::new(320, 120).unwrap();
        pm.fill(tiny_skia::Color::WHITE);
        draw_latex_field_rendered(
            &mut pm,
            &atlas,
            r"$$x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}$$",
            Rect::new(10.0, 10.0, 300.0, 100.0),
            6.0,
            12.0,
            7.0,
            [20, 24, 32, 255],
        );
        // Verify non-white pixels were rendered (fraction bar, radical, glyphs)
        let dark_pixels = pm
            .data()
            .chunks_exact(4)
            .filter(|px| px[0] < 200 || px[1] < 200 || px[2] < 200)
            .count();
        assert!(dark_pixels > 40, "expected rendered math pixels, got {dark_pixels}");
    }
}
