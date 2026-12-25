use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke as SkiaStroke, Transform};

use crate::model::{FontFamilyHint, Point, Rect};
use crate::render::text::{draw_text_rgba, measure_text_width, FontAtlas};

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

    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut text_buf = String::new();
    while i < chars.len() {
        if chars[i] == '$' {
            let is_display = i + 1 < chars.len() && chars[i + 1] == '$';
            let delim_len = if is_display { 2 } else { 1 };
            let start = i + delim_len;
            let mut end = None;
            let mut j = start;
            while j < chars.len() {
                if chars[j] == '$' {
                    if !is_display || (j + 1 < chars.len() && chars[j + 1] == '$') {
                        end = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let Some(close_pos) = end {
                if !text_buf.is_empty() {
                    out.push((false, std::mem::take(&mut text_buf)));
                }
                let math_src: String = chars[start..close_pos].iter().collect();
                out.push((true, math_src.trim().to_string()));
                i = close_pos + delim_len;
                continue;
            }
        }
        text_buf.push(chars[i]);
        i += 1;
    }
    if !text_buf.is_empty() {
        out.push((false, text_buf));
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
        "ldots" | "cdots" | "dots" => "…",
        "quad" => "  ",
        "qquad" => "    ",
        // Named standard functions
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "ln" | "log" | "exp" | "lim"
        | "det" | "max" | "min" | "sup" | "inf" | "arg" | "mod" => return format!("{cmd} "),
        other => return other.to_string(),
    }
    .to_string()
}

/// Measures a `MathNode` at font size `px` using `FontAtlas`.
pub fn measure_math_node(atlas: &FontAtlas, node: &MathNode, px: f32) -> MathBoxMetrics {
    let family = FontFamilyHint::Serif;
    let (base_asc, base_desc, _) = atlas.line_metrics(family, px);
    let desc = base_desc.abs().max(px * 0.22);
    let asc = base_asc.max(px * 0.72);
    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => {
            let is_big_op = matches!(s.as_str(), "∑" | "∏" | "∫" | "∮");
            let eff_px = if is_big_op { px * 1.45 } else { px };
            let w = measure_text_width(atlas, family, s, eff_px);
            let (a, d, _) = atlas.line_metrics(family, eff_px);
            MathBoxMetrics {
                width: w,
                ascent: a.max(eff_px * 0.72),
                descent: d.abs().max(eff_px * 0.22),
            }
        }
        MathNode::Row(items) => {
            let mut w = 0.0_f32;
            let mut max_a = asc * 0.8;
            let mut max_d = desc * 0.8;
            for item in items {
                let m = measure_math_node(atlas, item, px);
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
            let nm = measure_math_node(atlas, num, sub_px);
            let dm = measure_math_node(atlas, den, sub_px);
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
            let rm = measure_math_node(atlas, radicand, px);
            let hook_w = px * 0.55;
            let idx_w = index
                .as_ref()
                .map_or(0.0, |idx| measure_math_node(atlas, idx, (px * 0.55).max(5.0)).width * 0.65);
            MathBoxMetrics {
                width: idx_w + hook_w + rm.width + px * 0.16,
                ascent: rm.ascent + px * 0.22,
                descent: rm.descent,
            }
        }
        MathNode::Script { base, sub, sup } => {
            let bm = measure_math_node(atlas, base, px);
            let spx = (px * 0.68).max(5.5);
            let subm = sub.as_ref().map(|n| measure_math_node(atlas, n, spx));
            let supm = sup.as_ref().map(|n| measure_math_node(atlas, n, spx));
            let sw = subm.map_or(0.0, |m| m.width).max(supm.map_or(0.0, |m| m.width));
            let mut a = bm.ascent;
            let mut d = bm.descent;
            if let Some(sm) = supm {
                a = a.max(bm.ascent * 0.55 + sm.height());
            }
            if let Some(sm) = subm {
                d = d.max(bm.descent + sm.height() * 0.55);
            }
            MathBoxMetrics {
                width: bm.width + sw + px * 0.08,
                ascent: a,
                descent: d,
            }
        }
        MathNode::Accent { inner, .. } => {
            let im = measure_math_node(atlas, inner, px);
            MathBoxMetrics {
                width: im.width.max(px * 0.45),
                ascent: im.ascent + px * 0.28,
                descent: im.descent,
            }
        }
        MathNode::Delimited { open, close, inner } => {
            let im = measure_math_node(atlas, inner, px);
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
            let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut col_w = vec![0.0_f32; ncols];
            let mut total_h = 0.0_f32;
            let col_gap = px * 0.5;
            let row_gap = px * 0.25;
            for row in rows {
                let mut rh = cell_px;
                for (c, cell) in row.iter().enumerate() {
                    let cm = measure_math_node(atlas, cell, cell_px);
                    col_w[c] = col_w[c].max(cm.width);
                    rh = rh.max(cm.height());
                }
                total_h += rh;
            }
            if rows.len() > 1 {
                total_h += row_gap * (rows.len() - 1) as f32;
            }
            let inner_w: f32 = col_w.iter().sum::<f32>()
                + col_gap * ncols.saturating_sub(1) as f32;
            let dw = if *open != ' ' { px * 0.42 } else { 0.0 }
                + if *close != ' ' { px * 0.42 } else { 0.0 };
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
    let family = FontFamilyHint::Serif;
    let sw = (px * 0.068).clamp(0.9, 2.6);
    match node {
        MathNode::Text(s) | MathNode::Symbol(s) => {
            let is_big_op = matches!(s.as_str(), "∑" | "∏" | "∫" | "∮");
            let eff_px = if is_big_op { px * 1.45 } else { px };
            let mut pm = pixmap.as_mut();
            draw_text_rgba(&mut pm, atlas, family, s, x, baseline_y, eff_px, color);
        }
        MathNode::Row(items) => {
            let mut cx = x;
            for item in items {
                let m = measure_math_node(atlas, item, px);
                draw_math_node(pixmap, atlas, item, cx, baseline_y, px, color);
                cx += m.width;
            }
        }
        MathNode::Frac(num, den) => {
            let sub_px = (px * 0.82).max(6.0);
            let nm = measure_math_node(atlas, num, sub_px);
            let dm = measure_math_node(atlas, den, sub_px);
            let pad_x = px * 0.22;
            let w = nm.width.max(dm.width) + pad_x * 2.0;
            let axis_y = baseline_y - px * 0.30;
            let gap = px * 0.14;
            // Fraction bar
            draw_math_line(
                pixmap,
                Point::new(x + pad_x * 0.4, axis_y),
                Point::new(x + w - pad_x * 0.4, axis_y),
                color,
                sw,
            );
            // Numerator centered above bar
            let nx = x + (w - nm.width) * 0.5;
            let ny = axis_y - gap - nm.descent;
            draw_math_node(pixmap, atlas, num, nx, ny, sub_px, color);
            // Denominator centered below bar
            let dx = x + (w - dm.width) * 0.5;
            let dy = axis_y + gap + dm.ascent;
            draw_math_node(pixmap, atlas, den, dx, dy, sub_px, color);
        }
        MathNode::Sqrt { index, radicand } => {
            let rm = measure_math_node(atlas, radicand, px);
            let hook_w = px * 0.55;
            let idx_px = (px * 0.55).max(5.0);
            let idx_w = index
                .as_ref()
                .map_or(0.0, |idx| measure_math_node(atlas, idx, idx_px).width * 0.65);
            let rx = x + idx_w + hook_w;
            let top_y = baseline_y - rm.ascent - px * 0.14;
            let bot_y = baseline_y + rm.descent * 0.4;
            if let Some(idx) = index {
                draw_math_node(pixmap, atlas, idx, x, top_y + px * 0.45, idx_px, color);
            }
            // Crisp radical checkmark + vinculum overbar
            let pts = [
                (x + idx_w + hook_w * 0.05, baseline_y - px * 0.22),
                (x + idx_w + hook_w * 0.22, baseline_y - px * 0.28),
                (x + idx_w + hook_w * 0.46, bot_y),
                (rx - px * 0.06, top_y),
                (rx + rm.width + px * 0.10, top_y),
            ];
            draw_math_polyline(pixmap, &pts, color, sw);
            draw_math_node(pixmap, atlas, radicand, rx, baseline_y, px, color);
        }
        MathNode::Script { base, sub, sup } => {
            let bm = measure_math_node(atlas, base, px);
            draw_math_node(pixmap, atlas, base, x, baseline_y, px, color);
            let spx = (px * 0.68).max(5.5);
            let sx = x + bm.width + px * 0.04;
            if let Some(sup_node) = sup {
                let sm = measure_math_node(atlas, sup_node, spx);
                let sy = baseline_y - bm.ascent * 0.55 - sm.descent;
                draw_math_node(pixmap, atlas, sup_node, sx, sy, spx, color);
            }
            if let Some(sub_node) = sub {
                let sm = measure_math_node(atlas, sub_node, spx);
                let sy = baseline_y + sm.ascent * 0.45;
                draw_math_node(pixmap, atlas, sub_node, sx, sy, spx, color);
            }
        }
        MathNode::Accent { kind, inner } => {
            let im = measure_math_node(atlas, inner, px);
            draw_math_node(pixmap, atlas, inner, x, baseline_y, px, color);
            let ay = baseline_y - im.ascent - px * 0.12;
            let x0 = x + px * 0.04;
            let x1 = (x + im.width - px * 0.04).max(x0 + px * 0.35);
            match kind {
                AccentKind::Bar => {
                    draw_math_line(pixmap, Point::new(x0, ay), Point::new(x1, ay), color, sw);
                }
                AccentKind::Vec => {
                    draw_math_line(pixmap, Point::new(x0, ay), Point::new(x1, ay), color, sw);
                    let ah = px * 0.14;
                    draw_math_polyline(
                        pixmap,
                        &[(x1 - ah, ay - ah * 0.6), (x1, ay), (x1 - ah, ay + ah * 0.6)],
                        color,
                        sw,
                    );
                }
                AccentKind::Hat => {
                    let mid = (x0 + x1) * 0.5;
                    let ah = px * 0.16;
                    draw_math_polyline(
                        pixmap,
                        &[(x0, ay + ah * 0.4), (mid, ay - ah), (x1, ay + ah * 0.4)],
                        color,
                        sw,
                    );
                }
                AccentKind::Dot => {
                    let mid = (x0 + x1) * 0.5;
                    draw_math_line(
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
            let im = measure_math_node(atlas, inner, px);
            let top_y = baseline_y - im.ascent - px * 0.05;
            let bot_y = baseline_y + im.descent + px * 0.05;
            let mut cx = x;
            if *open != ' ' {
                draw_tall_delim(pixmap, *open, cx, top_y, bot_y, px * 0.35, color, sw);
                cx += px * 0.40;
            }
            draw_math_node(pixmap, atlas, inner, cx, baseline_y, px, color);
            cx += im.width + px * 0.06;
            if *close != ' ' {
                draw_tall_delim(pixmap, *close, cx, top_y, bot_y, px * 0.35, color, sw);
            }
        }
        MathNode::Matrix { open, close, rows } => {
            let cell_px = (px * 0.84).max(6.0);
            let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut col_w = vec![0.0_f32; ncols];
            let mut row_m: Vec<(f32, f32)> = Vec::with_capacity(rows.len());
            let col_gap = px * 0.5;
            let row_gap = px * 0.25;
            let mut total_h = 0.0_f32;
            for row in rows {
                let mut max_a = cell_px * 0.72;
                let mut max_d = cell_px * 0.25;
                for (c, cell) in row.iter().enumerate() {
                    let cm = measure_math_node(atlas, cell, cell_px);
                    col_w[c] = col_w[c].max(cm.width);
                    max_a = max_a.max(cm.ascent);
                    max_d = max_d.max(cm.descent);
                }
                row_m.push((max_a, max_d));
                total_h += max_a + max_d;
            }
            if rows.len() > 1 {
                total_h += row_gap * (rows.len() - 1) as f32;
            }
            let axis_y = baseline_y - px * 0.30;
            let top_y = axis_y - total_h * 0.5;
            let bot_y = axis_y + total_h * 0.5;
            let mut cx = x;
            if *open != ' ' {
                draw_tall_delim(pixmap, *open, cx, top_y, bot_y, px * 0.40, color, sw);
                cx += px * 0.46;
            }
            let inner_x0 = cx;
            let mut cur_y = top_y;
            for (r_idx, row) in rows.iter().enumerate() {
                let (ra, rd) = row_m[r_idx];
                let row_bl = cur_y + ra;
                let mut cell_x = inner_x0;
                for (c, cell) in row.iter().enumerate() {
                    let cm = measure_math_node(atlas, cell, cell_px);
                    draw_math_node(
                        pixmap,
                        atlas,
                        cell,
                        cell_x + (col_w[c] - cm.width) * 0.5,
                        row_bl,
                        cell_px,
                        color,
                    );
                    cell_x += col_w[c] + col_gap;
                }
                cur_y += ra + rd + row_gap;
            }
            let inner_w: f32 = col_w.iter().sum::<f32>()
                + col_gap * ncols.saturating_sub(1) as f32;
            if *close != ' ' {
                draw_tall_delim(
                    pixmap,
                    *close,
                    inner_x0 + inner_w + px * 0.08,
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
    let lines: Vec<&str> = value.lines().collect();
    if lines.is_empty() {
        return;
    }
    let avail_w = (rect.w - pad_x * 2.0).max(8.0);
    let avail_h = (rect.h - 6.0).max(8.0);

    // Boost display math font size generously inside spacious math/drawing boxes so equations
    // are immediately legible once you finish typing compact LaTeX!
    let target_max_px = if rect.h >= base_px * 2.4 {
        (base_px * 1.65).min((avail_h / lines.len() as f32) * 0.52).max(base_px * 1.15)
    } else {
        (base_px * 1.15).min(avail_h * 0.72).max(min_px)
    };

    // Parse each line's segments once
    let parsed_lines: Vec<Vec<(bool, MathNode, String)>> = lines
        .iter()
        .map(|line| {
            split_math_segments(line)
                .into_iter()
                .map(|(is_m, s)| {
                    let node = if is_m {
                        parse_latex_math(&s)
                    } else {
                        MathNode::Text(s.clone())
                    };
                    (is_m, node, s)
                })
                .collect()
        })
        .collect();

    // Auto-fit font size downward only if needed so rendered math fits inside `rect` cleanly
    let mut px = target_max_px.max(min_px);
    for _ in 0..16 {
        let mut max_line_w = 0.0_f32;
        let mut total_h = 0.0_f32;
        for segs in &parsed_lines {
            let mut lw = 0.0_f32;
            let mut lh = px * 1.1;
            for (is_m, node, txt) in segs {
                if *is_m {
                    let m = measure_math_node(atlas, node, px);
                    lw += m.width;
                    lh = lh.max(m.height());
                } else {
                    lw += measure_text_width(atlas, FontFamilyHint::Sans, txt, px * 0.92);
                }
            }
            max_line_w = max_line_w.max(lw);
            total_h += lh + px * 0.25;
        }
        if (max_line_w <= avail_w && total_h <= avail_h) || px <= min_px {
            break;
        }
        px = (px * 0.88).max(min_px);
    }

    // Center vertically inside tall display math boxes, or align neatly in single-line fields
    let mut line_dims: Vec<(f32, f32, f32)> = Vec::with_capacity(parsed_lines.len());
    let mut total_h = 0.0_f32;
    for segs in &parsed_lines {
        let mut lw = 0.0_f32;
        let mut max_a = px * 0.75;
        let mut max_d = px * 0.25;
        for (is_m, node, txt) in segs {
            if *is_m {
                let m = measure_math_node(atlas, node, px);
                lw += m.width;
                max_a = max_a.max(m.ascent);
                max_d = max_d.max(m.descent);
            } else {
                lw += measure_text_width(atlas, FontFamilyHint::Sans, txt, px * 0.92);
            }
        }
        line_dims.push((lw, max_a, max_d));
        total_h += max_a + max_d + px * 0.22;
    }

    let mut cur_y = if rect.h >= total_h + 6.0 {
        rect.y + (rect.h - total_h) * 0.5
    } else {
        rect.y + 3.0
    };

    for (line_idx, segs) in parsed_lines.iter().enumerate() {
        let (lw, la, ld) = line_dims[line_idx];
        let baseline_y = cur_y + la;
        if baseline_y - la > rect.bottom() {
            break;
        }
        // Center pure math display lines in spacious boxes; left-align mixed prose
        let pure_math = segs.len() == 1 && segs[0].0;
        let mut cx = if pure_math && rect.h >= px * 2.0 && lw < avail_w {
            rect.x + pad_x + (avail_w - lw) * 0.5
        } else {
            rect.x + pad_x
        };
        for (is_m, node, txt) in segs {
            if *is_m {
                let m = measure_math_node(atlas, node, px);
                draw_math_node(pixmap, atlas, node, cx, baseline_y, px, color);
                cx += m.width;
            } else {
                let tw = measure_text_width(atlas, FontFamilyHint::Sans, txt, px * 0.92);
                let mut pm = pixmap.as_mut();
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
                cx += tw;
            }
        }
        cur_y += la + ld + px * 0.22;
    }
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

fn draw_tall_delim(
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
            draw_math_polyline(pixmap, &pts, color, sw);
        }
        ')' => {
            let pts = [
                (x + w * 0.15, top_y),
                (x + w * 0.75, top_y + (bot_y - top_y) * 0.25),
                (x + w * 0.85, mid_y),
                (x + w * 0.75, bot_y - (bot_y - top_y) * 0.25),
                (x + w * 0.15, bot_y),
            ];
            draw_math_polyline(pixmap, &pts, color, sw);
        }
        '[' => {
            let pts = [
                (x + w * 0.85, top_y),
                (x + w * 0.2, top_y),
                (x + w * 0.2, bot_y),
                (x + w * 0.85, bot_y),
            ];
            draw_math_polyline(pixmap, &pts, color, sw);
        }
        ']' => {
            let pts = [
                (x + w * 0.15, top_y),
                (x + w * 0.8, top_y),
                (x + w * 0.8, bot_y),
                (x + w * 0.15, bot_y),
            ];
            draw_math_polyline(pixmap, &pts, color, sw);
        }
        '|' => {
            draw_math_line(
                pixmap,
                Point::new(x + w * 0.5, top_y),
                Point::new(x + w * 0.5, bot_y),
                color,
                sw,
            );
        }
        _ => {}
    }
}

fn draw_math_line(pixmap: &mut Pixmap, a: Point, b: Point, color: [u8; 4], width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(a.x, a.y);
    pb.line_to(b.x, b.y);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
        paint.anti_alias = true;
        let st = SkiaStroke {
            width,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn draw_math_polyline(pixmap: &mut Pixmap, pts: &[(f32, f32)], color: [u8; 4], width: f32) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        pb.line_to(x, y);
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], color[3]);
        paint.anti_alias = true;
        let st = SkiaStroke {
            width,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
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
