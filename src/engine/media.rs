//! Zero-extra-crate native media decoder (PNG, JPEG/WebP/BMP via Leptonica, pure-Rust SVG).
//!
//! Converts pasted/dropped/imported image files into compact PNG bytes ready for `PlacedImage`.

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path as SkPath, PathBuilder, Pixmap,
    PremultipliedColorU8, Rect as SkRect, Stroke as SkStroke, Transform,
};

extern "C" {
    fn cov_leptonica_decode_image(
        data: *const u8,
        len: usize,
        out_rgba: *mut *mut u8,
        out_w: *mut i32,
        out_h: *mut i32,
    ) -> i32;
    fn cov_leptonica_free(ptr: *mut c_void);
}

#[derive(Debug, Clone)]
pub struct DecodedMedia {
    pub width_px: u32,
    pub height_px: u32,
    pub png_bytes: Vec<u8>,
}

/// Decodes PNG, SVG, JPEG, WebP, BMP, TIFF, or GIF bytes into compact PNG bytes + pixel dimensions.
pub fn decode_image_bytes(bytes: &[u8], mime_hint: Option<&str>) -> Result<DecodedMedia, String> {
    if bytes.is_empty() {
        return Err("empty image data".to_string());
    }

    let is_svg_mime = mime_hint.is_some_and(|m| m.to_ascii_lowercase().contains("svg"));
    if is_svg_mime || looks_like_svg(bytes) {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "SVG payload is not valid UTF-8".to_string())?;
        return rasterize_svg_to_png(text, 768);
    }

    // PNG fast path: validate dimensions via tiny-skia without re-encoding
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        let pm = Pixmap::decode_png(bytes).map_err(|e| format!("PNG decode failed: {e}"))?;
        return Ok(DecodedMedia {
            width_px: pm.width(),
            height_px: pm.height(),
            png_bytes: bytes.to_vec(),
        });
    }

    // JPEG / WebP / BMP / GIF / TIFF via already-linked Leptonica
    decode_via_leptonica_to_png(bytes)
}

/// Reads and decodes an image/SVG file from disk.
pub fn decode_image_file(path: &Path) -> Result<DecodedMedia, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mime = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| match ext.to_ascii_lowercase().as_str() {
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            _ => "application/octet-stream",
        });
    decode_image_bytes(&bytes, mime)
}

/// Returns true if a file extension looks like a supported image/SVG format.
pub fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "svg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
            )
        })
}

/// Parses a `text/uri-list` payload (`file:///path/to/img.png\r\n...`) into local `PathBuf`s.
pub fn parse_uri_list_paths(raw: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let path_str = if let Some(rest) = trimmed.strip_prefix("file://") {
            // Strip optional `localhost` host prefix before leading `/`
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            percent_decode_utf8(rest)
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            continue;
        };
        if !path_str.is_empty() {
            out.push(PathBuf::from(path_str));
        }
    }
    out
}

fn percent_decode_utf8(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(512)];
    let Ok(s) = std::str::from_utf8(prefix) else {
        return false;
    };
    let t = s.trim_start_matches('\u{feff}').trim_start();
    t.starts_with("<svg") || (t.starts_with("<?xml") && s.contains("<svg"))
}

fn decode_via_leptonica_to_png(bytes: &[u8]) -> Result<DecodedMedia, String> {
    let mut raw_ptr: *mut u8 = std::ptr::null_mut();
    let mut w: i32 = 0;
    let mut h: i32 = 0;
    let rc = unsafe {
        cov_leptonica_decode_image(bytes.as_ptr(), bytes.len(), &mut raw_ptr, &mut w, &mut h)
    };
    if rc != 0 || raw_ptr.is_null() || w <= 0 || h <= 0 {
        return Err(format!("image decode failed (leptonica code {rc})"));
    }
    let width = w as u32;
    let height = h as u32;
    let nbytes = (width as usize) * (height as usize) * 4;
    let straight = unsafe { std::slice::from_raw_parts(raw_ptr, nbytes) };
    let mut pm = Pixmap::new(width, height).ok_or_else(|| "Pixmap::new failed".to_string())?;
    let dst = pm.pixels_mut();
    for (i, chunk) in straight.chunks_exact(4).enumerate() {
        let a = chunk[3];
        let r = ((chunk[0] as u16 * a as u16 + 127) / 255) as u8;
        let g = ((chunk[1] as u16 * a as u16 + 127) / 255) as u8;
        let b = ((chunk[2] as u16 * a as u16 + 127) / 255) as u8;
        dst[i] = PremultipliedColorU8::from_rgba(r, g, b, a)
            .unwrap_or(PremultipliedColorU8::TRANSPARENT);
    }
    unsafe {
        cov_leptonica_free(raw_ptr.cast());
    }
    let png_bytes = pm
        .encode_png()
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(DecodedMedia {
        width_px: width,
        height_px: height,
        png_bytes,
    })
}

// ============================================================================
// Pure-Rust Lightweight SVG Parser & `tiny-skia` High-DPI Rasterizer
// ============================================================================

#[derive(Debug, Clone)]
struct SvgStyle {
    fill: Option<[u8; 4]>,
    fill_opacity: f32,
    stroke: Option<[u8; 4]>,
    stroke_opacity: f32,
    stroke_width: f32,
    opacity: f32,
    line_cap: LineCap,
    line_join: LineJoin,
    fill_rule: FillRule,
    transform: Transform,
}

impl Default for SvgStyle {
    fn default() -> Self {
        Self {
            fill: Some([0, 0, 0, 255]),
            fill_opacity: 1.0,
            stroke: None,
            stroke_opacity: 1.0,
            stroke_width: 1.0,
            opacity: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            fill_rule: FillRule::Winding,
            transform: Transform::identity(),
        }
    }
}

/// Rasterizes a vector SVG string into a crisp high-DPI `tiny_skia::Pixmap`.
pub fn rasterize_svg_to_pixmap(svg: &str, max_dim: u32) -> Result<Pixmap, String> {
    let tokens = tokenize_xml(svg);
    if tokens.is_empty() {
        return Err("empty SVG document".to_string());
    }

    // Extract root `<svg>` dimensions / viewBox
    let mut vb = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    let mut has_vb = false;
    let mut attr_w: Option<f32> = None;
    let mut attr_h: Option<f32> = None;

    for tok in &tokens {
        if let XmlToken::Open { name, attrs, .. } = tok {
            if name.eq_ignore_ascii_case("svg") {
                for (k, v) in attrs {
                    if k.eq_ignore_ascii_case("viewBox") {
                        let nums = parse_number_list(v);
                        if nums.len() >= 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                            vb = (nums[0], nums[1], nums[2], nums[3]);
                            has_vb = true;
                        }
                    } else if k.eq_ignore_ascii_case("width") {
                        attr_w = parse_svg_length(v);
                    } else if k.eq_ignore_ascii_case("height") {
                        attr_h = parse_svg_length(v);
                    }
                }
                break;
            }
        }
    }

    let (vx, vy, vw, vh) = if has_vb {
        vb
    } else {
        let w = attr_w.unwrap_or(256.0).max(1.0);
        let h = attr_h.unwrap_or(256.0).max(1.0);
        (0.0, 0.0, w, h)
    };

    let target_max = max_dim.clamp(64, 2048) as f32;
    let aspect = (vw / vh).clamp(0.05, 20.0);
    let (out_w, out_h) = if vw >= vh {
        let w = target_max.round() as u32;
        let h = (target_max / aspect).round().max(1.0) as u32;
        (w, h)
    } else {
        let h = target_max.round() as u32;
        let w = (target_max * aspect).round().max(1.0) as u32;
        (w, h)
    };

    let mut pm = Pixmap::new(out_w, out_h).ok_or_else(|| "SVG Pixmap allocation failed".to_string())?;
    let sx = out_w as f32 / vw;
    let sy = out_h as f32 / vh;
    let root_xf = Transform::from_translate(-vx, -vy).post_scale(sx, sy);

    let mut root_style = SvgStyle::default();
    root_style.transform = root_xf;
    let mut stack: Vec<(String, SvgStyle)> = vec![("__root__".to_string(), root_style)];
    let mut defs_depth = 0usize;

    for tok in &tokens {
        match tok {
            XmlToken::Close { name } => {
                if name.eq_ignore_ascii_case("defs") || name.eq_ignore_ascii_case("clipPath") {
                    defs_depth = defs_depth.saturating_sub(1);
                }
                if stack.len() > 1 && stack.last().is_some_and(|(n, _)| n.eq_ignore_ascii_case(name))
                {
                    stack.pop();
                }
            }
            XmlToken::Open {
                name,
                attrs,
                self_closing,
            } => {
                let lower = name.to_ascii_lowercase();
                if lower == "defs" || lower == "clippath" {
                    if !*self_closing {
                        defs_depth += 1;
                    }
                    continue;
                }
                if defs_depth > 0 {
                    continue;
                }

                let parent_style = stack.last().map(|(_, s)| s.clone()).unwrap_or_default();
                let style = apply_svg_attrs(&parent_style, attrs);

                if let Some(sk_path) = build_svg_element_path(&lower, attrs) {
                    render_svg_path(&mut pm, &sk_path, &style);
                }

                if !*self_closing {
                    stack.push((lower, style));
                }
            }
        }
    }

    Ok(pm)
}

/// Rasterizes an SVG string into compact PNG bytes + dimensions.
pub fn rasterize_svg_to_png(svg: &str, max_dim: u32) -> Result<DecodedMedia, String> {
    let pm = rasterize_svg_to_pixmap(svg, max_dim)?;
    let width_px = pm.width();
    let height_px = pm.height();
    let png_bytes = pm
        .encode_png()
        .map_err(|e| format!("SVG PNG encode failed: {e}"))?;
    Ok(DecodedMedia {
        width_px,
        height_px,
        png_bytes,
    })
}

fn render_svg_path(pm: &mut Pixmap, path: &SkPath, style: &SvgStyle) {
    if let Some([r, g, b, a]) = style.fill {
        let eff_a = ((a as f32 / 255.0) * style.fill_opacity * style.opacity).clamp(0.0, 1.0);
        if eff_a > 0.002 {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(r, g, b, (eff_a * 255.0).round() as u8));
            paint.anti_alias = true;
            pm.fill_path(path, &paint, style.fill_rule, style.transform, None);
        }
    }
    if let Some([r, g, b, a]) = style.stroke {
        let eff_a = ((a as f32 / 255.0) * style.stroke_opacity * style.opacity).clamp(0.0, 1.0);
        if eff_a > 0.002 && style.stroke_width > 0.0 {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(r, g, b, (eff_a * 255.0).round() as u8));
            paint.anti_alias = true;
            let stroke = SkStroke {
                width: style.stroke_width,
                line_cap: style.line_cap,
                line_join: style.line_join,
                miter_limit: 4.0,
                dash: None,
            };
            pm.stroke_path(path, &paint, &stroke, style.transform, None);
        }
    }
}

fn apply_svg_attrs(parent: &SvgStyle, attrs: &[(String, String)]) -> SvgStyle {
    let mut s = parent.clone();
    // Apply presentation attributes first, then inline `style="..."` (CSS wins)
    let mut inline_style: Option<&str> = None;
    for (k, v) in attrs {
        if k.eq_ignore_ascii_case("style") {
            inline_style = Some(v.as_str());
            continue;
        }
        if k.eq_ignore_ascii_case("transform") {
            if let Some(local_xf) = parse_svg_transform(v) {
                s.transform = s.transform.pre_concat(local_xf);
            }
            continue;
        }
        apply_style_prop(&mut s, k, v);
    }
    if let Some(css) = inline_style {
        for decl in css.split(';') {
            if let Some((k, v)) = decl.split_once(':') {
                apply_style_prop(&mut s, k.trim(), v.trim());
            }
        }
    }
    s
}

fn apply_style_prop(s: &mut SvgStyle, key: &str, val: &str) {
    let k = key.to_ascii_lowercase();
    let v = val.trim();
    match k.as_str() {
        "fill" => {
            if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("transparent") {
                s.fill = None;
            } else if let Some(c) = parse_css_color(v) {
                s.fill = Some(c);
            }
        }
        "stroke" => {
            if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("transparent") {
                s.stroke = None;
            } else if let Some(c) = parse_css_color(v) {
                s.stroke = Some(c);
            }
        }
        "stroke-width" => {
            if let Some(w) = parse_svg_length(v) {
                s.stroke_width = w.max(0.0);
            }
        }
        "opacity" => {
            if let Ok(o) = v.parse::<f32>() {
                s.opacity = (s.opacity * o.clamp(0.0, 1.0)).clamp(0.0, 1.0);
            }
        }
        "fill-opacity" => {
            if let Ok(o) = v.parse::<f32>() {
                s.fill_opacity = o.clamp(0.0, 1.0);
            }
        }
        "stroke-opacity" => {
            if let Ok(o) = v.parse::<f32>() {
                s.stroke_opacity = o.clamp(0.0, 1.0);
            }
        }
        "stroke-linecap" => {
            s.line_cap = match v.to_ascii_lowercase().as_str() {
                "round" => LineCap::Round,
                "square" => LineCap::Square,
                _ => LineCap::Butt,
            };
        }
        "stroke-linejoin" => {
            s.line_join = match v.to_ascii_lowercase().as_str() {
                "round" => LineJoin::Round,
                "bevel" => LineJoin::Bevel,
                _ => LineJoin::Miter,
            };
        }
        "fill-rule" => {
            s.fill_rule = if v.eq_ignore_ascii_case("evenodd") {
                FillRule::EvenOdd
            } else {
                FillRule::Winding
            };
        }
        _ => {}
    }
}

fn attr_f32(attrs: &[(String, String)], key: &str, default: f32) -> f32 {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| parse_svg_length(v))
        .unwrap_or(default)
}

fn attr_str<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn build_svg_element_path(tag: &str, attrs: &[(String, String)]) -> Option<SkPath> {
    match tag {
        "path" => parse_svg_path_d(attr_str(attrs, "d")?),
        "rect" => {
            let x = attr_f32(attrs, "x", 0.0);
            let y = attr_f32(attrs, "y", 0.0);
            let w = attr_f32(attrs, "width", 0.0);
            let h = attr_f32(attrs, "height", 0.0);
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            let rx_raw = attr_str(attrs, "rx").and_then(parse_svg_length);
            let ry_raw = attr_str(attrs, "ry").and_then(parse_svg_length);
            let rx = rx_raw.or(ry_raw).unwrap_or(0.0).clamp(0.0, w * 0.5);
            let ry = ry_raw.or(rx_raw).unwrap_or(0.0).clamp(0.0, h * 0.5);
            if rx <= 0.01 && ry <= 0.01 {
                let r = SkRect::from_xywh(x, y, w, h)?;
                Some(PathBuilder::from_rect(r))
            } else {
                let k = 0.552_284_8_f32;
                let mut pb = PathBuilder::new();
                pb.move_to(x + rx, y);
                pb.line_to(x + w - rx, y);
                pb.cubic_to(x + w - rx * (1.0 - k), y, x + w, y + ry * (1.0 - k), x + w, y + ry);
                pb.line_to(x + w, y + h - ry);
                pb.cubic_to(
                    x + w,
                    y + h - ry * (1.0 - k),
                    x + w - rx * (1.0 - k),
                    y + h,
                    x + w - rx,
                    y + h,
                );
                pb.line_to(x + rx, y + h);
                pb.cubic_to(
                    x + rx * (1.0 - k),
                    y + h,
                    x,
                    y + h - ry * (1.0 - k),
                    x,
                    y + h - ry,
                );
                pb.line_to(x, y + ry);
                pb.cubic_to(x, y + ry * (1.0 - k), x + rx * (1.0 - k), y, x + rx, y);
                pb.close();
                pb.finish()
            }
        }
        "circle" => {
            let cx = attr_f32(attrs, "cx", 0.0);
            let cy = attr_f32(attrs, "cy", 0.0);
            let r = attr_f32(attrs, "r", 0.0);
            if r <= 0.0 {
                return None;
            }
            PathBuilder::from_circle(cx, cy, r)
        }
        "ellipse" => {
            let cx = attr_f32(attrs, "cx", 0.0);
            let cy = attr_f32(attrs, "cy", 0.0);
            let rx = attr_f32(attrs, "rx", 0.0);
            let ry = attr_f32(attrs, "ry", 0.0);
            if rx <= 0.0 || ry <= 0.0 {
                return None;
            }
            let r = SkRect::from_xywh(cx - rx, cy - ry, rx * 2.0, ry * 2.0)?;
            PathBuilder::from_oval(r)
        }
        "line" => {
            let x1 = attr_f32(attrs, "x1", 0.0);
            let y1 = attr_f32(attrs, "y1", 0.0);
            let x2 = attr_f32(attrs, "x2", 0.0);
            let y2 = attr_f32(attrs, "y2", 0.0);
            let mut pb = PathBuilder::new();
            pb.move_to(x1, y1);
            pb.line_to(x2, y2);
            pb.finish()
        }
        "polyline" | "polygon" => {
            let pts = parse_number_list(attr_str(attrs, "points")?);
            if pts.len() < 4 {
                return None;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(pts[0], pts[1]);
            for pair in pts[2..].chunks_exact(2) {
                pb.line_to(pair[0], pair[1]);
            }
            if tag == "polygon" {
                pb.close();
            }
            pb.finish()
        }
        _ => None,
    }
}

/// Parses SVG `<path d="...">` supporting M/m, L/l, H/h, V/v, C/c, S/s, Q/q, T/t, A/a, Z/z.
fn parse_svg_path_d(d: &str) -> Option<SkPath> {
    let bytes = d.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut pb = PathBuilder::new();

    let mut cur_x = 0.0_f32;
    let mut cur_y = 0.0_f32;
    let mut start_x = 0.0_f32;
    let mut start_y = 0.0_f32;
    let mut last_ctrl: Option<(f32, f32)> = None;
    let mut last_cmd = b' ';
    let mut cmd = b' ';

    let skip_sep = |idx: &mut usize| {
        while *idx < n && matches!(bytes[*idx], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            *idx += 1;
        }
    };

    let next_num = |idx: &mut usize| -> Option<f32> {
        skip_sep(idx);
        if *idx >= n {
            return None;
        }
        let start = *idx;
        if bytes[*idx] == b'+' || bytes[*idx] == b'-' {
            *idx += 1;
        }
        let mut saw_digit = false;
        while *idx < n && bytes[*idx].is_ascii_digit() {
            saw_digit = true;
            *idx += 1;
        }
        if *idx < n && bytes[*idx] == b'.' {
            *idx += 1;
            while *idx < n && bytes[*idx].is_ascii_digit() {
                saw_digit = true;
                *idx += 1;
            }
        }
        if !saw_digit {
            *idx = start;
            return None;
        }
        if *idx < n && (bytes[*idx] == b'e' || bytes[*idx] == b'E') {
            let exp_start = *idx;
            *idx += 1;
            if *idx < n && (bytes[*idx] == b'+' || bytes[*idx] == b'-') {
                *idx += 1;
            }
            let mut exp_digits = false;
            while *idx < n && bytes[*idx].is_ascii_digit() {
                exp_digits = true;
                *idx += 1;
            }
            if !exp_digits {
                *idx = exp_start;
            }
        }
        d[start..*idx].parse::<f32>().ok()
    };

    let next_flag = |idx: &mut usize| -> Option<bool> {
        skip_sep(idx);
        if *idx >= n {
            return None;
        }
        match bytes[*idx] {
            b'0' => {
                *idx += 1;
                Some(false)
            }
            b'1' => {
                *idx += 1;
                Some(true)
            }
            _ => None,
        }
    };

    while i < n {
        skip_sep(&mut i);
        if i >= n {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        } else if cmd == b' ' {
            break;
        }

        match cmd {
            b'M' | b'm' => {
                let Some(x) = next_num(&mut i) else { break };
                let Some(y) = next_num(&mut i) else { break };
                if cmd == b'm' {
                    cur_x += x;
                    cur_y += y;
                } else {
                    cur_x = x;
                    cur_y = y;
                }
                start_x = cur_x;
                start_y = cur_y;
                pb.move_to(cur_x, cur_y);
                last_ctrl = None;
                last_cmd = cmd;
                // Subsequent coordinate pairs after M/m are treated as L/l
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some(x) = next_num(&mut i) else { break };
                let Some(y) = next_num(&mut i) else { break };
                if cmd == b'l' {
                    cur_x += x;
                    cur_y += y;
                } else {
                    cur_x = x;
                    cur_y = y;
                }
                pb.line_to(cur_x, cur_y);
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'H' | b'h' => {
                let Some(x) = next_num(&mut i) else { break };
                cur_x = if cmd == b'h' { cur_x + x } else { x };
                pb.line_to(cur_x, cur_y);
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'V' | b'v' => {
                let Some(y) = next_num(&mut i) else { break };
                cur_y = if cmd == b'v' { cur_y + y } else { y };
                pb.line_to(cur_x, cur_y);
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (
                        cur_x + x1,
                        cur_y + y1,
                        cur_x + x2,
                        cur_y + y2,
                        cur_x + x,
                        cur_y + y,
                    )
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                pb.cubic_to(ax1, ay1, ax2, ay2, ax, ay);
                last_ctrl = Some((ax2, ay2));
                cur_x = ax;
                cur_y = ay;
                last_cmd = cmd;
            }
            b'S' | b's' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1) = if matches!(last_cmd, b'C' | b'c' | b'S' | b's') {
                    if let Some((lx, ly)) = last_ctrl {
                        (2.0 * cur_x - lx, 2.0 * cur_y - ly)
                    } else {
                        (cur_x, cur_y)
                    }
                } else {
                    (cur_x, cur_y)
                };
                let (ax2, ay2, ax, ay) = if cmd == b's' {
                    (cur_x + x2, cur_y + y2, cur_x + x, cur_y + y)
                } else {
                    (x2, y2, x, y)
                };
                pb.cubic_to(ax1, ay1, ax2, ay2, ax, ay);
                last_ctrl = Some((ax2, ay2));
                cur_x = ax;
                cur_y = ay;
                last_cmd = cmd;
            }
            b'Q' | b'q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1, ax, ay) = if cmd == b'q' {
                    (cur_x + x1, cur_y + y1, cur_x + x, cur_y + y)
                } else {
                    (x1, y1, x, y)
                };
                pb.quad_to(ax1, ay1, ax, ay);
                last_ctrl = Some((ax1, ay1));
                cur_x = ax;
                cur_y = ay;
                last_cmd = cmd;
            }
            b'T' | b't' => {
                let (Some(x), Some(y)) = (next_num(&mut i), next_num(&mut i)) else {
                    break;
                };
                let (ax1, ay1) = if matches!(last_cmd, b'Q' | b'q' | b'T' | b't') {
                    if let Some((lx, ly)) = last_ctrl {
                        (2.0 * cur_x - lx, 2.0 * cur_y - ly)
                    } else {
                        (cur_x, cur_y)
                    }
                } else {
                    (cur_x, cur_y)
                };
                let (ax, ay) = if cmd == b't' {
                    (cur_x + x, cur_y + y)
                } else {
                    (x, y)
                };
                pb.quad_to(ax1, ay1, ax, ay);
                last_ctrl = Some((ax1, ay1));
                cur_x = ax;
                cur_y = ay;
                last_cmd = cmd;
            }
            b'A' | b'a' => {
                let (
                    Some(rx),
                    Some(ry),
                    Some(x_rot),
                    Some(large_arc),
                    Some(sweep),
                    Some(x),
                    Some(y),
                ) = (
                    next_num(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                    next_flag(&mut i),
                    next_flag(&mut i),
                    next_num(&mut i),
                    next_num(&mut i),
                )
                else {
                    break;
                };
                let (ax, ay) = if cmd == b'a' {
                    (cur_x + x, cur_y + y)
                } else {
                    (x, y)
                };
                svg_arc_to_cubics(&mut pb, cur_x, cur_y, rx, ry, x_rot, large_arc, sweep, ax, ay);
                cur_x = ax;
                cur_y = ay;
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'Z' | b'z' => {
                pb.close();
                cur_x = start_x;
                cur_y = start_y;
                last_ctrl = None;
                last_cmd = cmd;
            }
            _ => break,
        }
    }

    pb.finish()
}

/// Converts an SVG elliptical arc `(x1,y1) -> (x2,y2)` into smooth cubic Bézier segments (W3C SVG F.6.5).
#[allow(clippy::too_many_arguments)]
fn svg_arc_to_cubics(
    pb: &mut PathBuilder,
    x1: f32,
    y1: f32,
    rx_in: f32,
    ry_in: f32,
    x_axis_rot_deg: f32,
    large_arc: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) {
    if (x1 - x2).abs() < 1e-5 && (y1 - y2).abs() < 1e-5 {
        return;
    }
    let mut rx = rx_in.abs() as f64;
    let mut ry = ry_in.abs() as f64;
    if rx < 1e-5 || ry < 1e-5 {
        pb.line_to(x2, y2);
        return;
    }

    let phi = (x_axis_rot_deg as f64).to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx2 = (x1 - x2) as f64 * 0.5;
    let dy2 = (y1 - y2) as f64 * 0.5;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-12);
    let coef = (num / den).sqrt() * if large_arc == sweep { -1.0 } else { 1.0 };
    let cxp = coef * ((rx * y1p) / ry);
    let cyp = coef * (-(ry * x1p) / rx);

    let cx = cos_phi * cxp - sin_phi * cyp + (x1 + x2) as f64 * 0.5;
    let cy = sin_phi * cxp + cos_phi * cyp + (y1 + y2) as f64 * 0.5;

    let vec_angle = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux * vx + uy * vy;
        let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt().max(1e-12);
        let a = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 {
            -a
        } else {
            a
        }
    };

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;

    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f64::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f64::consts::TAU;
    }

    let segs = ((dtheta.abs() / (std::f64::consts::FRAC_PI_2)).ceil() as usize).max(1);
    let step = dtheta / segs as f64;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();

    let map_pt = |px: f64, py: f64| -> (f32, f32) {
        let sx = px * rx;
        let sy = py * ry;
        (
            (cos_phi * sx - sin_phi * sy + cx) as f32,
            (sin_phi * sx + cos_phi * sy + cy) as f32,
        )
    };

    let mut t = theta1;
    for _ in 0..segs {
        let t2 = t + step;
        let (st1, ct1) = t.sin_cos();
        let (st2, ct2) = t2.sin_cos();
        let (c1x, c1y) = map_pt(ct1 - alpha * st1, st1 + alpha * ct1);
        let (c2x, c2y) = map_pt(ct2 + alpha * st2, st2 - alpha * ct2);
        let (ex, ey) = map_pt(ct2, st2);
        pb.cubic_to(c1x, c1y, c2x, c2y, ex, ey);
        t = t2;
    }
}

fn parse_svg_transform(raw: &str) -> Option<Transform> {
    let mut xf = Transform::identity();
    let mut rest = raw.trim();
    let mut any = false;
    while !rest.is_empty() {
        let Some(lp) = rest.find('(') else { break };
        let fn_name = rest[..lp].trim().to_ascii_lowercase();
        let after_lp = &rest[lp + 1..];
        let Some(rp) = after_lp.find(')') else { break };
        let args = parse_number_list(&after_lp[..rp]);
        let local = match fn_name.as_str() {
            "translate" if !args.is_empty() => {
                Transform::from_translate(args[0], args.get(1).copied().unwrap_or(0.0))
            }
            "scale" if !args.is_empty() => {
                Transform::from_scale(args[0], args.get(1).copied().unwrap_or(args[0]))
            }
            "rotate" if !args.is_empty() => {
                if args.len() >= 3 {
                    Transform::from_rotate_at(args[0], args[1], args[2])
                } else {
                    Transform::from_rotate(args[0])
                }
            }
            "skewx" if !args.is_empty() => {
                Transform::from_skew(args[0].to_radians().tan(), 0.0)
            }
            "skewy" if !args.is_empty() => {
                Transform::from_skew(0.0, args[0].to_radians().tan())
            }
            "matrix" if args.len() >= 6 => {
                Transform::from_row(args[0], args[1], args[2], args[3], args[4], args[5])
            }
            _ => Transform::identity(),
        };
        xf = xf.pre_concat(local);
        any = true;
        rest = after_lp[rp + 1..].trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    }
    any.then_some(xf)
}

fn parse_svg_length(s: &str) -> Option<f32> {
    let t = s.trim();
    let num_part = t
        .trim_end_matches("px")
        .trim_end_matches("pt")
        .trim_end_matches("em")
        .trim_end_matches("mm")
        .trim_end_matches("cm")
        .trim();
    num_part.parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_number_list(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        while i < n
            && !matches!(bytes[i], b'0'..=b'9' | b'+' | b'-' | b'.')
        {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        if bytes[i] == b'+' || bytes[i] == b'-' {
            i += 1;
        }
        while i < n && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i < n && bytes[i] == b'.' {
            i += 1;
            while i < n && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i < n && (bytes[i] == b'e' || bytes[i] == b'E') {
            i += 1;
            if i < n && (bytes[i] == b'+' || bytes[i] == b'-') {
                i += 1;
            }
            while i < n && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        if let Ok(v) = s[start..i].parse::<f32>() {
            out.push(v);
        } else {
            i += 1;
        }
    }
    out
}

fn parse_css_color(raw: &str) -> Option<[u8; 4]> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        let h = |idx: usize| -> Option<u8> { hex_val(*b.get(idx)?) };
        return match b.len() {
            3 => Some([h(0)? * 17, h(1)? * 17, h(2)? * 17, 255]),
            4 => Some([h(0)? * 17, h(1)? * 17, h(2)? * 17, h(3)? * 17]),
            6 => Some([
                (h(0)? << 4) | h(1)?,
                (h(2)? << 4) | h(3)?,
                (h(4)? << 4) | h(5)?,
                255,
            ]),
            8 => Some([
                (h(0)? << 4) | h(1)?,
                (h(2)? << 4) | h(3)?,
                (h(4)? << 4) | h(5)?,
                (h(6)? << 4) | h(7)?,
            ]),
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
        .and_then(|r| r.strip_suffix(')'))
    {
        let nums = parse_number_list(inner);
        if nums.len() >= 3 {
            let a = if nums.len() >= 4 {
                if nums[3] <= 1.0 {
                    (nums[3].clamp(0.0, 1.0) * 255.0).round() as u8
                } else {
                    nums[3].clamp(0.0, 255.0).round() as u8
                }
            } else {
                255
            };
            return Some([
                nums[0].clamp(0.0, 255.0).round() as u8,
                nums[1].clamp(0.0, 255.0).round() as u8,
                nums[2].clamp(0.0, 255.0).round() as u8,
                a,
            ]);
        }
    }
    match lower.as_str() {
        "black" => Some([0, 0, 0, 255]),
        "white" => Some([255, 255, 255, 255]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "lime" => Some([0, 255, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        "yellow" => Some([255, 255, 0, 255]),
        "cyan" | "aqua" => Some([0, 255, 255, 255]),
        "magenta" | "fuchsia" => Some([255, 0, 255, 255]),
        "gray" | "grey" => Some([128, 128, 128, 255]),
        "darkgray" | "darkgrey" => Some([169, 169, 169, 255]),
        "lightgray" | "lightgrey" => Some([211, 211, 211, 255]),
        "silver" => Some([192, 192, 192, 255]),
        "orange" => Some([255, 165, 0, 255]),
        "purple" => Some([128, 0, 128, 255]),
        "violet" => Some([238, 130, 238, 255]),
        "indigo" => Some([75, 0, 130, 255]),
        "pink" => Some([255, 192, 203, 255]),
        "brown" => Some([165, 42, 42, 255]),
        "navy" => Some([0, 0, 128, 255]),
        "teal" => Some([0, 128, 128, 255]),
        "olive" => Some([128, 128, 0, 255]),
        "maroon" => Some([128, 0, 0, 255]),
        "gold" => Some([255, 215, 0, 255]),
        "coral" => Some([255, 127, 80, 255]),
        "crimson" => Some([220, 20, 60, 255]),
        "steelblue" => Some([70, 130, 180, 255]),
        "royalblue" => Some([65, 105, 225, 255]),
        "forestgreen" => Some([34, 139, 34, 255]),
        "dodgerblue" => Some([30, 144, 255, 255]),
        "currentcolor" => Some([0, 0, 0, 255]),
        _ => None,
    }
}

enum XmlToken {
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close {
        name: String,
    },
}

fn tokenize_xml(src: &str) -> Vec<XmlToken> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;

    while i < n {
        let Some(lt_rel) = src[i..].find('<') else {
            break;
        };
        i += lt_rel + 1;
        if i >= n {
            break;
        }
        // Skip comments `<!-- ... -->`
        if src[i..].starts_with("!--") {
            if let Some(end_rel) = src[i + 3..].find("-->") {
                i += 3 + end_rel + 3;
                continue;
            } else {
                break;
            }
        }
        // Skip processing instructions / doctypes `<?...?>` / `<!...>`
        if bytes[i] == b'?' || bytes[i] == b'!' {
            if let Some(gt_rel) = src[i..].find('>') {
                i += gt_rel + 1;
                continue;
            } else {
                break;
            }
        }
        // Closing tag `</name>`
        if bytes[i] == b'/' {
            i += 1;
            let start = i;
            while i < n && bytes[i] != b'>' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let name = src[start..i].to_string();
            if let Some(gt_rel) = src[i..].find('>') {
                i += gt_rel + 1;
            }
            out.push(XmlToken::Close { name });
            continue;
        }

        // Opening tag `<name attr="val" ... [/]>`
        let name_start = i;
        while i < n && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
            i += 1;
        }
        let name = src[name_start..i].to_string();
        let mut attrs = Vec::new();
        let mut self_closing = false;

        while i < n {
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= n {
                break;
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                self_closing = true;
                i += 1;
                if i < n && bytes[i] == b'>' {
                    i += 1;
                }
                break;
            }
            let k_start = i;
            while i < n
                && bytes[i] != b'='
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            let key = src[k_start..i].to_string();
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut val = String::new();
            if i < n && bytes[i] == b'=' {
                i += 1;
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < n && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i];
                    i += 1;
                    let v_start = i;
                    while i < n && bytes[i] != quote {
                        i += 1;
                    }
                    val = src[v_start..i].to_string();
                    if i < n {
                        i += 1;
                    }
                } else {
                    let v_start = i;
                    while i < n && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                    val = src[v_start..i].to_string();
                }
            }
            if !key.is_empty() {
                attrs.push((key, val));
            }
        }

        if !name.is_empty() {
            out.push(XmlToken::Open {
                name,
                attrs,
                self_closing,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_parser_renders_shapes_paths_arcs_transforms_and_colors() {
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 80">
                <rect x="4" y="4" width="112" height="72" rx="8" fill="#1e40af" stroke="#0f172a" stroke-width="2" />
                <g transform="translate(60, 40) rotate(15)">
                    <circle cx="-20" cy="0" r="14" fill="rgb(245, 158, 11)" opacity="0.9" />
                    <path d="M 0 -18 L 18 14 L -18 14 Z" fill="white" />
                    <path d="M 10 -12 A 12 12 0 1 1 10 12" fill="none" stroke="crimson" stroke-width="3" stroke-linecap="round" />
                </g>
            </svg>
        "##;
        let decoded = decode_image_bytes(svg.as_bytes(), Some("image/svg+xml")).unwrap();
        assert_eq!(decoded.width_px, 768);
        assert_eq!(decoded.height_px, 512);
        let pm = Pixmap::decode_png(&decoded.png_bytes).unwrap();
        let non_empty = pm.pixels().iter().filter(|p| p.alpha() > 0).count();
        assert!(non_empty > 200_000, "expected crisp rasterized SVG pixels, got {non_empty}");
    }

    #[test]
    fn decodes_png_and_bmp_via_leptonica_and_parses_uri_list() {
        // 4x4 red PNG
        let mut pm = Pixmap::new(4, 4).unwrap();
        pm.fill(Color::from_rgba8(220, 40, 40, 255));
        let png = pm.encode_png().unwrap();
        let dec = decode_image_bytes(&png, Some("image/png")).unwrap();
        assert_eq!((dec.width_px, dec.height_px), (4, 4));

        // Minimal 2x2 24-bit BMP decoded via Leptonica bridge
        let mut bmp: Vec<u8> = vec![
            b'B', b'M', 70, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0, // file header (14B)
            40, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 24, 0, // BITMAPINFOHEADER
            0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        // 2 rows x (2*3 bytes + 2 bytes padding) in BGR
        bmp.extend_from_slice(&[200, 100, 30, 200, 100, 30, 0, 0]);
        bmp.extend_from_slice(&[200, 100, 30, 200, 100, 30, 0, 0]);
        let dec_bmp = decode_image_bytes(&bmp, Some("image/bmp")).unwrap();
        assert_eq!((dec_bmp.width_px, dec_bmp.height_px), (2, 2));
        let out_pm = Pixmap::decode_png(&dec_bmp.png_bytes).unwrap();
        let p0 = out_pm.pixels()[0];
        assert_eq!((p0.red(), p0.green(), p0.blue(), p0.alpha()), (30, 100, 200, 255));

        // URI-list parsing
        let paths = parse_uri_list_paths("# comment\r\nfile:///tmp/my%20diagram.svg\r\nfile://localhost/tmp/photo.jpg\n");
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], PathBuf::from("/tmp/my diagram.svg"));
        assert_eq!(paths[1], PathBuf::from("/tmp/photo.jpg"));
    }
}
