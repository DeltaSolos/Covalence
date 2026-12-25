use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use fontdue::{Font, FontSettings};
use tiny_skia::PixmapMut;

use crate::model::FontFamilyHint;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    family: u8,
    ch: char,
    size_tenths: u32,
}

#[derive(Debug, Clone)]
struct CachedGlyph {
    xmin: i32,
    ymin: i32,
    width: usize,
    height: usize,
    advance_width: f32,
    bitmap: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct StyledFontEntry {
    pub font: Font,
    pub synthetic_bold: bool,
    pub synthetic_italic: bool,
}

/// System TTF/OTF font atlas with Sans, Serif, and Monospace slots, lazy CJK/Unicode
/// fallback font loading (zero cold-start cost for ASCII/Latin), lazy native system font
/// family & Bold/Italic variant resolution, a glyph raster cache,
/// and a built-in 5x7 ASCII bitmap fallback so text always renders even in fontless sandboxes.
pub struct FontAtlas {
    sans: Option<Font>,
    serif: Option<Font>,
    mono: Option<Font>,
    fallback_fonts: Mutex<Vec<Font>>,
    tried_blocks: Mutex<HashSet<u32>>,
    styled_fonts: Mutex<HashMap<(String, bool, bool), Option<Arc<StyledFontEntry>>>>,
    installed_families: Mutex<Option<Vec<String>>>,
    cache: Mutex<HashMap<GlyphKey, Arc<CachedGlyph>>>,
}

impl Default for FontAtlas {
    fn default() -> Self {
        Self::new(None)
    }
}

impl FontAtlas {
    /// Discovers system Sans, Serif, and Monospace fonts, preferring `user_default_font_path`
    /// if provided. Never panics when no fonts exist.
    pub fn new(user_default_font_path: Option<&Path>) -> Self {
        let mut sans = user_default_font_path.and_then(load_font_file);
        let mut serif: Option<Font> = None;
        let mut mono: Option<Font> = None;

        // 1. O(1) direct probe via COVALENCE_FONT_DIR (set by Nix wrapper / devShell)
        if let Ok(font_dir) = std::env::var("COVALENCE_FONT_DIR") {
            let dir = Path::new(&font_dir);
            if sans.is_none() {
                sans = load_font_file(&dir.join("DejaVuSans.ttf"));
            }
            if serif.is_none() {
                serif = load_font_file(&dir.join("DejaVuSerif.ttf"));
            }
            if mono.is_none() {
                mono = load_font_file(&dir.join("DejaVuSansMono.ttf"));
            }
        }

        // 2. O(1) direct probe of well-known Linux/NixOS system font files (zero directory walks)
        const SANS_CANDIDATES: &[&str] = &[
            "/run/current-system/sw/share/X11/fonts/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ];
        const SERIF_CANDIDATES: &[&str] = &[
            "/run/current-system/sw/share/X11/fonts/DejaVuSerif.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
            "/usr/share/fonts/TTF/DejaVuSerif.ttf",
            "/usr/share/fonts/liberation/LiberationSerif-Regular.ttf",
        ];
        const MONO_CANDIDATES: &[&str] = &[
            "/run/current-system/sw/share/X11/fonts/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
        ];

        if sans.is_none() {
            sans = SANS_CANDIDATES.iter().find_map(|p| load_font_file(Path::new(p)));
        }
        if serif.is_none() {
            serif = SERIF_CANDIDATES.iter().find_map(|p| load_font_file(Path::new(p)));
        }
        if mono.is_none() {
            mono = MONO_CANDIDATES.iter().find_map(|p| load_font_file(Path::new(p)));
        }

        // 3. Tightly bounded scan of user font dirs only if still missing any family
        if sans.is_none() || serif.is_none() || mono.is_none() {
            let mut search_dirs: Vec<PathBuf> = Vec::new();
            if let Some(home) = std::env::var_os("HOME") {
                let h = PathBuf::from(home);
                search_dirs.push(h.join(".local/share/fonts"));
                search_dirs.push(h.join(".fonts"));
            }
            let mut budget = 64usize;
            for dir in &search_dirs {
                if (sans.is_some() && serif.is_some() && mono.is_some()) || budget == 0 {
                    break;
                }
                if dir.is_dir() {
                    scan_font_dir(dir, 0, &mut budget, &mut sans, &mut serif, &mut mono);
                }
            }
        }

        // 4. Last-resort fc-match ONLY if zero system fonts were discovered
        if sans.is_none() && serif.is_none() && mono.is_none() {
            sans = fc_match_font("sans");
        }

        Self {
            sans,
            serif,
            mono,
            fallback_fonts: Mutex::new(Vec::new()),
            tried_blocks: Mutex::new(HashSet::new()),
            styled_fonts: Mutex::new(HashMap::new()),
            installed_families: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Creates an atlas backed exclusively by the built-in 5x7 ASCII bitmap fallback.
    pub fn empty_fallback() -> Self {
        Self {
            sans: None,
            serif: None,
            mono: None,
            fallback_fonts: Mutex::new(Vec::new()),
            tried_blocks: Mutex::new(HashSet::new()),
            styled_fonts: Mutex::new(HashMap::new()),
            installed_families: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Lazily enumerates all native installed system font families via `fc-list : family`
    /// (cached once per process; zero cold-start overhead). Always prepends `Sans`, `Serif`,
    /// and `Monospace` for quick access.
    pub fn list_system_font_families(&self) -> Vec<String> {
        if let Ok(guard) = self.installed_families.lock() {
            if let Some(cached) = guard.as_ref() {
                return cached.clone();
            }
        }
        let mut set = std::collections::BTreeSet::<String>::new();
        if let Ok(output) = Command::new("fc-list").args([":", "family"]).output() {
            if output.status.success() {
                if let Ok(stdout) = std::str::from_utf8(&output.stdout) {
                    for line in stdout.lines() {
                        for part in line.split(',') {
                            let fam = part.trim();
                            if !fam.is_empty() && fam.len() <= 64 {
                                set.insert(fam.to_string());
                            }
                        }
                    }
                }
            }
        }
        let mut out = vec![
            "Sans".to_string(),
            "Serif".to_string(),
            "Monospace".to_string(),
        ];
        for fam in set {
            if !matches!(fam.as_str(), "Sans" | "Serif" | "Monospace") {
                out.push(fam);
            }
        }
        if let Ok(mut guard) = self.installed_families.lock() {
            *guard = Some(out.clone());
        }
        out
    }

    /// Lazily resolves a native font face for `(family, custom_family, bold, italic)`,
    /// caching the parsed `Font` in memory. Falls back cleanly to synthetic bold/italic flags
    /// if the installed family lacks a dedicated bold or italic face.
    pub fn resolve_styled_font(
        &self,
        family: FontFamilyHint,
        custom_family: Option<&str>,
        bold: bool,
        italic: bool,
    ) -> Option<Arc<StyledFontEntry>> {
        let fam_name = custom_family
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(match family {
                FontFamilyHint::Sans => "Sans",
                FontFamilyHint::Serif => "Serif",
                FontFamilyHint::Monospace => "Monospace",
            });
        // Fast path: default upright family already loaded in `self.sans`/`serif`/`mono`
        if !bold
            && !italic
            && matches!(fam_name, "Sans" | "Serif" | "Monospace")
        {
            return None;
        }
        let key = (fam_name.to_string(), bold, italic);
        if let Ok(guard) = self.styled_fonts.lock() {
            if let Some(hit) = guard.get(&key) {
                return hit.clone();
            }
        }

        let resolved = resolve_native_styled_font_uncached(fam_name, family, bold, italic);
        if let Ok(mut guard) = self.styled_fonts.lock() {
            if guard.len() > 128 {
                guard.clear();
            }
            guard.insert(key, resolved.clone());
        }
        resolved
    }

    /// Returns `(ascent, descent_positive, line_height)` in pixels for a styled font face.
    pub fn styled_line_metrics(
        &self,
        family: FontFamilyHint,
        custom_family: Option<&str>,
        bold: bool,
        italic: bool,
        size_px: f32,
    ) -> (f32, f32, f32) {
        let size = size_px.max(1.0);
        if let Some(entry) = self.resolve_styled_font(family, custom_family, bold, italic) {
            if let Some(lm) = entry.font.horizontal_line_metrics(size) {
                let ascent = lm.ascent.max(size * 0.6);
                let descent = (-lm.descent).max(size * 0.15);
                let line_h = lm.new_line_size.max(ascent + descent + 1.0);
                return (ascent, descent, line_h);
            }
        }
        self.line_metrics(family, size)
    }

    /// Returns the loaded font for `family`, falling back to `Sans`, `Serif`, or `Monospace` if
    /// the requested slot is unavailable.
    pub fn font(&self, family: FontFamilyHint) -> Option<&Font> {
        match family {
            FontFamilyHint::Sans => self.sans.as_ref().or(self.serif.as_ref()).or(self.mono.as_ref()),
            FontFamilyHint::Serif => self.serif.as_ref().or(self.sans.as_ref()).or(self.mono.as_ref()),
            FontFamilyHint::Monospace => self.mono.as_ref().or(self.sans.as_ref()).or(self.serif.as_ref()),
        }
    }

    pub fn has_system_font(&self, family: FontFamilyHint) -> bool {
        self.font(family).is_some()
    }

    /// Returns `(ascent, descent_positive, line_height)` in pixels for the given family & size.
    pub fn line_metrics(&self, family: FontFamilyHint, size_px: f32) -> (f32, f32, f32) {
        let size = size_px.max(1.0);
        if let Some(font) = self.font(family) {
            if let Some(lm) = font.horizontal_line_metrics(size) {
                let ascent = lm.ascent.max(size * 0.6);
                let descent = (-lm.descent).max(size * 0.15);
                let line_h = lm.new_line_size.max(ascent + descent + 1.0);
                return (ascent, descent, line_h);
            }
        }
        let scale = (size / 7.0).max(1.0);
        let ascent = 6.0 * scale;
        let descent = 2.0 * scale;
        (ascent, descent, (ascent + descent + scale).ceil())
    }

    fn rasterize_cached(
        &self,
        family: FontFamilyHint,
        font: &Font,
        ch: char,
        size_px: f32,
    ) -> Arc<CachedGlyph> {
        let size_tenths = (size_px.max(1.0) * 10.0).round() as u32;
        let key = GlyphKey {
            family: family.to_u8(),
            ch,
            size_tenths,
        };
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return Arc::clone(cached);
            }
        }
        let (metrics, bitmap) = font.rasterize(ch, size_tenths as f32 / 10.0);
        let glyph = Arc::new(CachedGlyph {
            xmin: metrics.xmin,
            ymin: metrics.ymin,
            width: metrics.width,
            height: metrics.height,
            advance_width: metrics.advance_width,
            bitmap,
        });
        if let Ok(mut guard) = self.cache.lock() {
            if guard.len() > 4096 {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&glyph));
        }
        glyph
    }

    /// Ensures a system fallback font containing `ch` (e.g., CJK / Chinese / Japanese / Korean)
    /// is lazily loaded on first encounter via `fc-match :charset=<hex>`. Zero cost at startup.
    fn ensure_fallback_for(&self, ch: char) {
        if let Ok(fb) = self.fallback_fonts.lock() {
            if fb.iter().any(|f| f.lookup_glyph_index(ch) != 0) {
                return;
            }
        }
        let block = (ch as u32) >> 8;
        if let Ok(mut tried) = self.tried_blocks.lock() {
            if !tried.insert(block) {
                return;
            }
        }
        if let Some(font) = fc_match_font_for_char(ch) {
            if font.lookup_glyph_index(ch) != 0 {
                if let Ok(mut fb) = self.fallback_fonts.lock() {
                    fb.push(font);
                }
            }
        }
    }

    fn rasterize_fallback_cached(&self, ch: char, size_px: f32) -> Option<Arc<CachedGlyph>> {
        let size_tenths = (size_px.max(1.0) * 10.0).round() as u32;
        let key = GlyphKey {
            family: 255,
            ch,
            size_tenths,
        };
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return Some(Arc::clone(cached));
            }
        }
        self.ensure_fallback_for(ch);
        let glyph = {
            let fb = self.fallback_fonts.lock().ok()?;
            let font = fb.iter().find(|f| f.lookup_glyph_index(ch) != 0)?;
            let (metrics, bitmap) = font.rasterize(ch, size_tenths as f32 / 10.0);
            Arc::new(CachedGlyph {
                xmin: metrics.xmin,
                ymin: metrics.ymin,
                width: metrics.width,
                height: metrics.height,
                advance_width: metrics.advance_width,
                bitmap,
            })
        };
        if let Ok(mut guard) = self.cache.lock() {
            if guard.len() > 4096 {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&glyph));
        }
        Some(glyph)
    }

    fn measure_fallback_char(&self, ch: char, size_px: f32) -> Option<f32> {
        let size = size_px.max(1.0);
        self.ensure_fallback_for(ch);
        let fb = self.fallback_fonts.lock().ok()?;
        let font = fb.iter().find(|f| f.lookup_glyph_index(ch) != 0)?;
        Some(font.metrics(ch, size).advance_width)
    }
}

/// Measures rendered text width using `font_atlas` (with lazy CJK/Unicode fallback when needed).
pub fn measure_text_width(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    size_px: f32,
) -> f32 {
    let size = size_px.max(1.0);
    match font_atlas.font(family) {
        Some(f) => text
            .chars()
            .map(|ch| {
                if f.lookup_glyph_index(ch) != 0 || ch == ' ' {
                    f.metrics(ch, size).advance_width
                } else {
                    font_atlas
                        .measure_fallback_char(ch, size)
                        .unwrap_or_else(|| 6.0 * (size / 7.0).max(1.0))
                }
            })
            .sum(),
        None => {
            let scale = (size / 7.0).max(1.0);
            text.chars().count() as f32 * 6.0 * scale
        }
    }
}

/// Measures rendered text width using an optional `fontdue::Font` (falling back to 5x7 metrics).
pub fn measure_text_width_opt(font: Option<&Font>, text: &str, size_px: f32) -> f32 {
    let size = size_px.max(1.0);
    match font {
        Some(f) => text.chars().map(|ch| f.metrics(ch, size).advance_width).sum(),
        None => {
            let scale = (size / 7.0).max(1.0);
            text.chars().count() as f32 * 6.0 * scale
        }
    }
}

/// Shrinks `initial_size` until `text` fits within `max_width`, never going below `min_floor`.
pub fn fit_font_size(
    font: Option<&Font>,
    text: &str,
    max_width: f32,
    initial_size: f32,
    min_floor: f32,
) -> f32 {
    let floor = min_floor.max(1.0);
    let mut size = initial_size.max(floor);
    if text.is_empty() || max_width <= 1.0 {
        return size;
    }
    let width = measure_text_width_opt(font, text, size);
    if width <= max_width {
        return size;
    }
    // Proportional initial estimate followed by a quick tightening loop.
    let est = (size * (max_width / width)).clamp(floor, size);
    size = est;
    while size > floor && measure_text_width_opt(font, text, size) > max_width {
        size = (size - 0.5).max(floor);
    }
    size
}

/// Word-wraps `text` into lines that fit within `max_width` at `font_size`, respecting explicit
/// newlines, preserving typed spaces (including trailing spaces while editing), and breaking
/// oversized single words cleanly across characters.
pub fn wrap_lines(font: Option<&Font>, text: &str, font_size: f32, max_width: f32) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let limit = max_width.max(4.0);
    let mut out = Vec::new();

    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            out.push(String::new());
            continue;
        }
        // Tokenize preserving whitespace runs so typing spaces at the end of a line is always visible
        let mut tokens: Vec<&str> = Vec::new();
        let bytes = paragraph.as_bytes();
        let mut start = 0;
        while start < bytes.len() {
            let is_ws = paragraph[start..].chars().next().is_some_and(|c| c == ' ' || c == '\t');
            let mut end = start;
            for (rel, ch) in paragraph[start..].char_indices() {
                let ch_ws = ch == ' ' || ch == '\t';
                if ch_ws != is_ws {
                    break;
                }
                end = start + rel + ch.len_utf8();
            }
            if end == start {
                let ch_len = paragraph[start..].chars().next().map_or(1, |c| c.len_utf8());
                end = start + ch_len;
            }
            tokens.push(&paragraph[start..end]);
            start = end;
        }

        let mut current = String::new();
        let mut current_w = 0.0_f32;
        for tok in tokens {
            let is_ws = tok.chars().all(|c| c == ' ' || c == '\t');
            let tok_w = measure_text_width_opt(font, tok, font_size);

            if current_w + tok_w <= limit {
                current.push_str(tok);
                current_w += tok_w;
            } else if is_ws {
                // Keep a trailing space on the line if we're at the end, or wrap cleanly before next word
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    current_w = 0.0;
                }
            } else {
                if !current.is_empty() {
                    out.push(current.trim_end().to_string());
                    current.clear();
                    current_w = 0.0;
                }
                if tok_w <= limit {
                    current.push_str(tok);
                    current_w = tok_w;
                } else {
                    // Break oversized word character by character using incremental width.
                    let mut chunk = String::new();
                    let mut chunk_w = 0.0_f32;
                    for ch in tok.chars() {
                        let cw = match font {
                            Some(f) => f.metrics(ch, font_size.max(1.0)).advance_width,
                            None => 6.0 * (font_size.max(1.0) / 7.0).max(1.0),
                        };
                        if !chunk.is_empty() && chunk_w + cw > limit {
                            out.push(std::mem::take(&mut chunk));
                            chunk_w = 0.0;
                        }
                        chunk.push(ch);
                        chunk_w += cw;
                    }
                    if !chunk.is_empty() {
                        current = chunk;
                        current_w = chunk_w;
                    }
                }
            }
        }
        out.push(current);
    }

    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Draws antialiased text onto a premultiplied RGBA `tiny_skia::PixmapMut` at `(x, baseline_y)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_rgba(
    pixmap: &mut PixmapMut<'_>,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    x: f32,
    baseline_y: f32,
    size_px: f32,
    color: [u8; 4],
) {
    if text.is_empty() || color[3] == 0 {
        return;
    }
    let size = size_px.max(1.0);
    let mut pen_x = x;

    if let Some(font) = font_atlas.font(family) {
        for ch in text.chars() {
            if font.lookup_glyph_index(ch) == 0 && ch != ' ' {
                if let Some(glyph) = font_atlas.rasterize_fallback_cached(ch, size) {
                    let gx = pen_x.round() as i32 + glyph.xmin;
                    let gy = baseline_y.round() as i32 - glyph.height as i32 - glyph.ymin;
                    blit_coverage(pixmap, gx, gy, glyph.width, glyph.height, &glyph.bitmap, color);
                    pen_x += glyph.advance_width;
                    continue;
                }
                draw_bitmap_char(pixmap, ch, pen_x, baseline_y, size, color);
                pen_x += 6.0 * (size / 7.0).max(1.0);
                continue;
            }
            let glyph = font_atlas.rasterize_cached(family, font, ch, size);
            let gx = pen_x.round() as i32 + glyph.xmin;
            let gy = baseline_y.round() as i32 - glyph.height as i32 - glyph.ymin;
            blit_coverage(pixmap, gx, gy, glyph.width, glyph.height, &glyph.bitmap, color);
            pen_x += glyph.advance_width;
        }
    } else {
        let scale = (size / 7.0).max(1.0);
        for ch in text.chars() {
            draw_bitmap_char(pixmap, ch, pen_x, baseline_y, size, color);
            pen_x += 6.0 * scale;
        }
    }
}

/// Measures a single character's advance width with full native font/bold/italic support.
pub fn measure_styled_char_width(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    custom_family: Option<&str>,
    bold: bool,
    italic: bool,
    ch: char,
    size_px: f32,
) -> f32 {
    let size = size_px.max(1.0);
    if let Some(entry) = font_atlas.resolve_styled_font(family, custom_family, bold, italic) {
        if entry.font.lookup_glyph_index(ch) != 0 || ch == ' ' {
            let adv = entry.font.metrics(ch, size).advance_width;
            return if entry.synthetic_bold { adv + (size * 0.045).clamp(0.4, 1.4) } else { adv };
        }
    }
    if let Some(f) = font_atlas.font(family) {
        if f.lookup_glyph_index(ch) != 0 || ch == ' ' {
            let adv = f.metrics(ch, size).advance_width;
            return if bold { adv + (size * 0.045).clamp(0.4, 1.4) } else { adv };
        }
        if let Some(fb_w) = font_atlas.measure_fallback_char(ch, size) {
            return if bold { fb_w + (size * 0.045).clamp(0.4, 1.4) } else { fb_w };
        }
    }
    6.0 * (size / 7.0).max(1.0)
}

/// Draws a single styled character (supporting native installed fonts, real or synthetic
/// bold/italic, and lazy Unicode/CJK fallback) and returns its horizontal advance width.
#[allow(clippy::too_many_arguments)]
pub fn draw_styled_char_rgba(
    pixmap: &mut PixmapMut<'_>,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    custom_family: Option<&str>,
    bold: bool,
    italic: bool,
    ch: char,
    x: f32,
    baseline_y: f32,
    size_px: f32,
    color: [u8; 4],
) -> f32 {
    let size = size_px.max(1.0);
    if color[3] == 0 {
        return measure_styled_char_width(font_atlas, family, custom_family, bold, italic, ch, size);
    }

    if let Some(entry) = font_atlas.resolve_styled_font(family, custom_family, bold, italic) {
        if entry.font.lookup_glyph_index(ch) != 0 || ch == ' ' {
            let (metrics, bitmap) = entry.font.rasterize(ch, size);
            let gx = x.round() as i32 + metrics.xmin;
            let gy = baseline_y.round() as i32 - metrics.height as i32 - metrics.ymin;
            blit_coverage_styled(
                pixmap,
                gx,
                gy,
                metrics.width,
                metrics.height,
                &bitmap,
                color,
                entry.synthetic_bold,
                entry.synthetic_italic,
                baseline_y.round() as i32,
            );
            return if entry.synthetic_bold {
                metrics.advance_width + (size * 0.045).clamp(0.4, 1.4)
            } else {
                metrics.advance_width
            };
        }
    }

    if let Some(font) = font_atlas.font(family) {
        if font.lookup_glyph_index(ch) == 0 && ch != ' ' {
            if let Some(glyph) = font_atlas.rasterize_fallback_cached(ch, size) {
                let gx = x.round() as i32 + glyph.xmin;
                let gy = baseline_y.round() as i32 - glyph.height as i32 - glyph.ymin;
                blit_coverage_styled(
                    pixmap,
                    gx,
                    gy,
                    glyph.width,
                    glyph.height,
                    &glyph.bitmap,
                    color,
                    bold,
                    italic,
                    baseline_y.round() as i32,
                );
                return if bold {
                    glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
                } else {
                    glyph.advance_width
                };
            }
            draw_bitmap_char(pixmap, ch, x, baseline_y, size, color);
            return 6.0 * (size / 7.0).max(1.0);
        }
        let glyph = font_atlas.rasterize_cached(family, font, ch, size);
        let gx = x.round() as i32 + glyph.xmin;
        let gy = baseline_y.round() as i32 - glyph.height as i32 - glyph.ymin;
        blit_coverage_styled(
            pixmap,
            gx,
            gy,
            glyph.width,
            glyph.height,
            &glyph.bitmap,
            color,
            bold,
            italic,
            baseline_y.round() as i32,
        );
        return if bold {
            glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
        } else {
            glyph.advance_width
        };
    }

    draw_bitmap_char(pixmap, ch, x, baseline_y, size, color);
    6.0 * (size / 7.0).max(1.0)
}

#[allow(clippy::too_many_arguments)]
fn blit_coverage_styled(
    pixmap: &mut PixmapMut<'_>,
    gx: i32,
    gy: i32,
    gw: usize,
    gh: usize,
    bitmap: &[u8],
    color: [u8; 4],
    synthetic_bold: bool,
    synthetic_italic: bool,
    baseline_iy: i32,
) {
    if !synthetic_bold && !synthetic_italic {
        blit_coverage(pixmap, gx, gy, gw, gh, bitmap, color);
        return;
    }
    if gw == 0 || gh == 0 || color[3] == 0 {
        return;
    }
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let data = pixmap.data_mut();
    let cr = color[0] as u32;
    let cg = color[1] as u32;
    let cb = color[2] as u32;
    let ca = color[3] as u32;
    let pw_usize = pw as usize;

    let passes: &[i32] = if synthetic_bold { &[0, 1] } else { &[0] };
    for &bold_dx in passes {
        for row in 0..gh {
            let py = gy + row as i32;
            if py < 0 || py >= ph {
                continue;
            }
            let slant_dx = if synthetic_italic {
                ((baseline_iy - py) as f32 * 0.22).round() as i32
            } else {
                0
            };
            let row_offset = row * gw;
            let dst_row = py as usize * pw_usize;
            for col in 0..gw {
                let cov = bitmap[row_offset + col] as u32;
                if cov == 0 {
                    continue;
                }
                let px = gx + col as i32 + slant_dx + bold_dx;
                if px < 0 || px >= pw {
                    continue;
                }
                let src_a = if ca == 255 {
                    cov
                } else {
                    (cov * ca + 127) / 255
                };
                if src_a == 0 {
                    continue;
                }
                let idx = (dst_row + px as usize) * 4;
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
                    data[idx] = ((cr * src_a + dr * inv_a + 127) / 255) as u8;
                    data[idx + 1] = ((cg * src_a + dg * inv_a + 127) / 255) as u8;
                    data[idx + 2] = ((cb * src_a + db * inv_a + 127) / 255) as u8;
                    data[idx + 3] = (src_a + (da * inv_a + 127) / 255).min(255) as u8;
                }
            }
        }
    }
}

fn resolve_native_styled_font_uncached(
    fam_name: &str,
    family: FontFamilyHint,
    bold: bool,
    italic: bool,
) -> Option<Arc<StyledFontEntry>> {
    // 1. Direct O(1) lookup in COVALENCE_FONT_DIR for standard DejaVu bold/oblique faces
    if matches!(fam_name, "Sans" | "Serif" | "Monospace") {
        if let Ok(font_dir) = std::env::var("COVALENCE_FONT_DIR") {
            let dir = Path::new(&font_dir);
            let fname = match (family, bold, italic) {
                (FontFamilyHint::Sans, true, true) => Some("DejaVuSans-BoldOblique.ttf"),
                (FontFamilyHint::Sans, true, false) => Some("DejaVuSans-Bold.ttf"),
                (FontFamilyHint::Sans, false, true) => Some("DejaVuSans-Oblique.ttf"),
                (FontFamilyHint::Serif, true, true) => Some("DejaVuSerif-BoldItalic.ttf"),
                (FontFamilyHint::Serif, true, false) => Some("DejaVuSerif-Bold.ttf"),
                (FontFamilyHint::Serif, false, true) => Some("DejaVuSerif-Italic.ttf"),
                (FontFamilyHint::Monospace, true, true) => Some("DejaVuSansMono-BoldOblique.ttf"),
                (FontFamilyHint::Monospace, true, false) => Some("DejaVuSansMono-Bold.ttf"),
                (FontFamilyHint::Monospace, false, true) => Some("DejaVuSansMono-Oblique.ttf"),
                _ => None,
            };
            if let Some(name) = fname {
                if let Some(font) = load_font_file(&dir.join(name)) {
                    return Some(Arc::new(StyledFontEntry {
                        font,
                        synthetic_bold: false,
                        synthetic_italic: false,
                    }));
                }
            }
        }
    }

    // 2. Native fontconfig resolution (`fc-match`) for any installed system font & style
    let mut pattern = match fam_name {
        "Sans" => "sans-serif".to_string(),
        "Serif" => "serif".to_string(),
        "Monospace" => "monospace".to_string(),
        other => other.to_string(),
    };
    if bold {
        pattern.push_str(":weight=bold");
    }
    if italic {
        pattern.push_str(":slant=italic");
    }
    let output = Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}\n%{weight}\n%{slant}\n", &pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let out = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = out.lines();
    let path_str = lines.next()?.trim();
    if path_str.is_empty() {
        return None;
    }
    let raw_idx: u32 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let idx = raw_idx & 0xFFFF;
    let weight: i32 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(80);
    let slant: i32 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let font = load_font_file_index(Path::new(path_str), idx)?;
    let got_bold = weight >= 180 || path_str.to_ascii_lowercase().contains("bold");
    let got_italic = slant > 0
        || path_str.to_ascii_lowercase().contains("italic")
        || path_str.to_ascii_lowercase().contains("oblique");
    Some(Arc::new(StyledFontEntry {
        font,
        synthetic_bold: bold && !got_bold,
        synthetic_italic: italic && !got_italic,
    }))
}

fn blit_coverage(
    pixmap: &mut PixmapMut<'_>,
    gx: i32,
    gy: i32,
    gw: usize,
    gh: usize,
    bitmap: &[u8],
    color: [u8; 4],
) {
    if gw == 0 || gh == 0 || color[3] == 0 {
        return;
    }
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let row_start = (-gy).max(0) as usize;
    let row_end = (ph - gy).clamp(0, gh as i32) as usize;
    let col_start = (-gx).max(0) as usize;
    let col_end = (pw - gx).clamp(0, gw as i32) as usize;
    if row_start >= row_end || col_start >= col_end {
        return;
    }

    let data = pixmap.data_mut();
    let cr = color[0] as u32;
    let cg = color[1] as u32;
    let cb = color[2] as u32;
    let ca = color[3] as u32;
    let pw_usize = pw as usize;

    for row in row_start..row_end {
        let py = (gy + row as i32) as usize;
        let row_offset = row * gw;
        let dst_row = py * pw_usize;
        for col in col_start..col_end {
            let cov = bitmap[row_offset + col] as u32;
            if cov == 0 {
                continue;
            }
            let src_a = if ca == 255 {
                cov
            } else {
                (cov * ca + 127) / 255
            };
            if src_a == 0 {
                continue;
            }
            let px = (gx + col as i32) as usize;
            let idx = (dst_row + px) * 4;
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
                data[idx] = ((cr * src_a + dr * inv_a + 127) / 255) as u8;
                data[idx + 1] = ((cg * src_a + dg * inv_a + 127) / 255) as u8;
                data[idx + 2] = ((cb * src_a + db * inv_a + 127) / 255) as u8;
                data[idx + 3] = (src_a + (da * inv_a + 127) / 255).min(255) as u8;
            }
        }
    }
}

fn draw_bitmap_char(
    pixmap: &mut PixmapMut<'_>,
    ch: char,
    x: f32,
    baseline_y: f32,
    size_px: f32,
    color: [u8; 4],
) {
    let rows = glyph_5x7(ch);
    let scale = (size_px / 7.0).max(1.0);
    let desc_shift = if matches!(ch, 'g' | 'j' | 'p' | 'q' | 'y') {
        scale
    } else {
        0.0
    };
    let top_y = baseline_y - 6.5 * scale + desc_shift;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let data = pixmap.data_mut();
    let cr = color[0] as u32;
    let cg = color[1] as u32;
    let cb = color[2] as u32;
    let ca = color[3] as u32;
    let inv_a = 255 - ca;
    let cell = scale.ceil() as i32;

    for (r, bits) in rows.iter().enumerate() {
        let py0 = (top_y + r as f32 * scale).round() as i32;
        for c in 0..5 {
            if (bits & (1 << (4 - c))) == 0 {
                continue;
            }
            let px0 = (x + c as f32 * scale).round() as i32;
            for dy in 0..cell {
                let py = py0 + dy;
                if py < 0 || py >= ph {
                    continue;
                }
                for dx in 0..cell {
                    let px = px0 + dx;
                    if px < 0 || px >= pw {
                        continue;
                    }
                    let idx = ((py as usize) * (pw as usize) + (px as usize)) * 4;
                    if ca == 255 {
                        data[idx] = cr as u8;
                        data[idx + 1] = cg as u8;
                        data[idx + 2] = cb as u8;
                        data[idx + 3] = 255;
                    } else {
                        let dr = data[idx] as u32;
                        let dg = data[idx + 1] as u32;
                        let db = data[idx + 2] as u32;
                        let da = data[idx + 3] as u32;
                        data[idx] = ((cr * ca + dr * inv_a + 127) / 255) as u8;
                        data[idx + 1] = ((cg * ca + dg * inv_a + 127) / 255) as u8;
                        data[idx + 2] = ((cb * ca + db * inv_a + 127) / 255) as u8;
                        data[idx + 3] = (ca + (da * inv_a + 127) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

fn load_font_file(path: &Path) -> Option<Font> {
    let bytes = fs::read(path).ok()?;
    Font::from_bytes(bytes, FontSettings::default()).ok()
}

fn classify_font_filename(name_lower: &str) -> Option<FontFamilyHint> {
    if !(name_lower.ends_with(".ttf") || name_lower.ends_with(".otf")) {
        return None;
    }
    // Prefer regular upright weights over bold/italic when scanning.
    let is_italic = name_lower.contains("italic") || name_lower.contains("oblique");
    let is_bold = name_lower.contains("bold");
    if is_italic || is_bold {
        return None;
    }
    if name_lower.contains("mono")
        || name_lower.contains("courier")
        || name_lower.contains("consola")
        || name_lower.contains("inconsolata")
        || name_lower.contains("hack")
        || name_lower.contains("fira") && name_lower.contains("code")
    {
        Some(FontFamilyHint::Monospace)
    } else if name_lower.contains("serif") && !name_lower.contains("sans")
        || name_lower.contains("times")
        || name_lower.contains("georgia")
        || name_lower.contains("garamond")
    {
        Some(FontFamilyHint::Serif)
    } else if name_lower.contains("sans")
        || name_lower.contains("inter")
        || name_lower.contains("roboto")
        || name_lower.contains("noto")
        || name_lower.contains("liberation")
        || name_lower.contains("cantarell")
        || name_lower.contains("adwaita")
    {
        Some(FontFamilyHint::Sans)
    } else {
        None
    }
}

fn scan_font_dir(
    dir: &Path,
    depth: u8,
    budget: &mut usize,
    sans: &mut Option<Font>,
    serif: &mut Option<Font>,
    mono: &mut Option<Font>,
) {
    if depth > 2 || *budget == 0 || (sans.is_some() && serif.is_some() && mono.is_some()) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *budget == 0 || (sans.is_some() && serif.is_some() && mono.is_some()) {
            return;
        }
        *budget -= 1;
        let path = entry.path();
        if path.is_dir() {
            scan_font_dir(&path, depth + 1, budget, sans, serif, mono);
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let low = fname.to_ascii_lowercase();
        match classify_font_filename(&low) {
            Some(FontFamilyHint::Sans) if sans.is_none() => *sans = load_font_file(&path),
            Some(FontFamilyHint::Serif) if serif.is_none() => *serif = load_font_file(&path),
            Some(FontFamilyHint::Monospace) if mono.is_none() => *mono = load_font_file(&path),
            _ => {}
        }
    }
}

fn load_font_file_index(path: &Path, collection_index: u32) -> Option<Font> {
    let bytes = fs::read(path).ok()?;
    let settings = FontSettings {
        collection_index,
        ..Default::default()
    };
    Font::from_bytes(bytes, settings).ok()
}

fn fc_match_font(pattern: &str) -> Option<Font> {
    let output = Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}\n", pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let out = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = out.lines();
    let path_str = lines.next()?.trim();
    if path_str.is_empty() {
        return None;
    }
    // Fontconfig packs named variable-font instance in the upper 16 bits of `index`;
    // the TTC collection face index is in the lower 16 bits (`idx & 0xFFFF`).
    let idx: u32 = lines
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|v| v & 0xFFFF)
        .unwrap_or(0);
    load_font_file_index(Path::new(path_str), idx)
}

fn fc_match_font_for_char(ch: char) -> Option<Font> {
    let pattern = format!(":charset={:x}", ch as u32);
    // Use `fc-match -s` (sorted fallback list) so if the top match is a CFF2 variable font or
    // bitmap .pcf.gz that fontdue cannot rasterize, we cleanly fall through to the first font
    // that actually rasterizes non-empty pixels for `ch` (e.g., Noto CJK static / Unifont OTF).
    let output = Command::new("fc-match")
        .args(["-s", "-f", "%{file}\t%{index}\n", &pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let out = std::str::from_utf8(&output.stdout).ok()?;
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    for line in out.lines().take(32) {
        let mut parts = line.split('\t');
        let path_str = match parts.next() {
            Some(p) if !p.trim().is_empty() => p.trim(),
            _ => continue,
        };
        let low = path_str.to_ascii_lowercase();
        if !(low.ends_with(".ttf")
            || low.ends_with(".otf")
            || low.ends_with(".ttc")
            || low.ends_with(".otc"))
        {
            continue;
        }
        let idx: u32 = parts
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|v| v & 0xFFFF)
            .unwrap_or(0);
        if !seen.insert((path_str.to_string(), idx)) {
            continue;
        }
        if let Some(font) = load_font_file_index(Path::new(path_str), idx) {
            if font.lookup_glyph_index(ch) != 0 {
                let (_, bmp) = font.rasterize(ch, 16.0);
                if bmp.iter().any(|&b| b > 0) {
                    return Some(font);
                }
            }
        }
    }
    None
}

/// Compact built-in 5x7 ASCII bitmap glyphs (rows top-to-bottom, bit 4 is leftmost pixel).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x08, 0x14, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        ';' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '`' => [0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x10, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0F, 0x11, 0x0F, 0x01, 0x11, 0x0E],
        'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
        'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'q' => [0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1E, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x11, 0x11, 0x0F, 0x01, 0x11, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x08, 0x15, 0x02, 0x00, 0x00, 0x00],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    #[test]
    fn fit_font_size_shrinks_and_respects_floor() {
        let big = fit_font_size(None, "Hello World Example", 40.0, 18.0, 7.0);
        assert!(big < 18.0);
        assert!(big >= 7.0);

        let short = fit_font_size(None, "Hi", 200.0, 14.0, 6.0);
        assert!((short - 14.0).abs() < 1e-3);

        let floored = fit_font_size(None, "ABCDEFGHIJKLMNOPQRSTUVWXYZ", 5.0, 16.0, 8.0);
        assert!((floored - 8.0).abs() < 1e-3);
    }

    #[test]
    fn wrap_lines_respects_width_and_newlines() {
        let lines = wrap_lines(None, "one two three four five\nsix", 10.0, 75.0);
        assert!(lines.len() >= 3);
        assert_eq!(lines.last().map(String::as_str), Some("six"));

        let broken = wrap_lines(None, "Supercalifragilistic", 10.0, 50.0);
        assert!(broken.len() >= 2);
        assert_eq!(broken.concat(), "Supercalifragilistic");
    }

    #[test]
    fn fallback_bitmap_font_renders_pixels() {
        let atlas = FontAtlas::empty_fallback();
        let mut pixmap = Pixmap::new(120, 32).unwrap();
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            &atlas,
            FontFamilyHint::Sans,
            "OK 123",
            4.0,
            20.0,
            12.0,
            [255, 255, 255, 255],
        );
        let non_zero = pixmap.data().iter().filter(|&&b| b != 0).count();
        assert!(non_zero > 20);
        assert!(measure_text_width(&atlas, FontFamilyHint::Sans, "OK", 12.0) > 0.0);
    }
}
