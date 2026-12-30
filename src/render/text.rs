use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use fontdue::{Font, FontSettings};
use tiny_skia::PixmapMut;

use crate::model::FontFamilyHint;

const GLYPH_CACHE_LIMIT: usize = 4096;
const STYLED_FAMILY_CACHE_LIMIT: usize = 128;
const FALLBACK_FONT_ID: u32 = 255;
const FIRST_STYLED_FONT_ID: u32 = 256;

#[derive(Default)]
struct FastGlyphHasher(u64);

impl Hasher for FastGlyphHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = (h.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517cc1b727220a95);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
    }
}

type FastGlyphBuildHasher = BuildHasherDefault<FastGlyphHasher>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    font_id: u32,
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

struct GlyphCache {
    map: HashMap<GlyphKey, (Arc<CachedGlyph>, u64), FastGlyphBuildHasher>,
    tick: u64,
}

impl GlyphCache {
    fn new() -> Self {
        Self {
            map: HashMap::with_hasher(FastGlyphBuildHasher::default()),
            tick: 0,
        }
    }

    #[inline]
    fn get(&mut self, key: &GlyphKey) -> Option<Arc<CachedGlyph>> {
        let next_tick = self.tick.wrapping_add(1);
        let entry = self.map.get_mut(key)?;
        self.tick = next_tick;
        entry.1 = next_tick;
        Some(Arc::clone(&entry.0))
    }

    #[inline]
    fn get_ref(&mut self, key: &GlyphKey) -> Option<&CachedGlyph> {
        let next_tick = self.tick.wrapping_add(1);
        let entry = self.map.get_mut(key)?;
        self.tick = next_tick;
        entry.1 = next_tick;
        Some(&entry.0)
    }

    fn insert(&mut self, key: GlyphKey, glyph: Arc<CachedGlyph>) {
        if self.map.len() >= GLYPH_CACHE_LIMIT && !self.map.contains_key(&key) {
            self.evict_half();
        }
        self.tick = self.tick.wrapping_add(1);
        self.map.insert(key, (glyph, self.tick));
    }

    fn evict_half(&mut self) {
        let len = self.map.len();
        if len < 2 {
            return;
        }
        let mut ticks: Vec<u64> = self.map.values().map(|(_, t)| *t).collect();
        let mid = len / 2;
        let (_, &mut cutoff, _) = ticks.select_nth_unstable(mid);
        self.map.retain(|_, (_, t)| *t > cutoff);
    }
}

#[derive(Debug, Clone)]
pub struct StyledFontEntry {
    pub font_id: u32,
    pub font: Arc<Font>,
    pub synthetic_bold: bool,
    pub synthetic_italic: bool,
}

struct GlobalFontFileCache {
    files: HashMap<(PathBuf, u32), (u32, Arc<Font>)>,
    next_font_id: u32,
}

impl GlobalFontFileCache {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
            next_font_id: FIRST_STYLED_FONT_ID,
        }
    }
}

fn global_font_files() -> &'static Mutex<GlobalFontFileCache> {
    static GLOBAL_FILES: OnceLock<Mutex<GlobalFontFileCache>> = OnceLock::new();
    GLOBAL_FILES.get_or_init(|| Mutex::new(GlobalFontFileCache::new()))
}

fn load_shared_font_file(path: &Path, collection_index: u32) -> Option<(u32, Arc<Font>)> {
    let key = (path.to_path_buf(), collection_index);
    if let Ok(guard) = global_font_files().lock() {
        if let Some((id, font)) = guard.files.get(&key) {
            return Some((*id, Arc::clone(font)));
        }
    }
    let font = Arc::new(load_font_file_index(path, collection_index)?);
    if let Ok(mut guard) = global_font_files().lock() {
        if let Some((existing_id, existing_font)) = guard.files.get(&key) {
            return Some((*existing_id, Arc::clone(existing_font)));
        }
        let id = guard.next_font_id;
        guard.next_font_id = guard.next_font_id.saturating_add(1);
        guard.files.insert(key, (id, Arc::clone(&font)));
        Some((id, font))
    } else {
        Some((FIRST_STYLED_FONT_ID, font))
    }
}

fn load_shared_font_path(path: &Path) -> Option<Arc<Font>> {
    load_shared_font_file(path, 0).map(|(_, f)| f)
}

fn global_default_sans() -> Option<Arc<Font>> {
    static DEFAULT_SANS: OnceLock<Option<Arc<Font>>> = OnceLock::new();
    DEFAULT_SANS
        .get_or_init(|| {
            if let Ok(font_dir) = std::env::var("COVALENCE_FONT_DIR") {
                if let Some(f) = load_shared_font_path(&Path::new(&font_dir).join("DejaVuSans.ttf")) {
                    return Some(f);
                }
            }
            if let Some(f) = SANS_CANDIDATES
                .iter()
                .find_map(|p| load_shared_font_path(Path::new(p)))
            {
                return Some(f);
            }
            if let Some(f) = scan_user_font_dirs_for(FontFamilyHint::Sans) {
                return Some(f);
            }
            fc_match_font("sans").map(Arc::new)
        })
        .clone()
}

fn global_default_serif() -> Option<Arc<Font>> {
    static DEFAULT_SERIF: OnceLock<Option<Arc<Font>>> = OnceLock::new();
    DEFAULT_SERIF
        .get_or_init(|| load_lazy_family(FontFamilyHint::Serif))
        .clone()
}

fn global_default_mono() -> Option<Arc<Font>> {
    static DEFAULT_MONO: OnceLock<Option<Arc<Font>>> = OnceLock::new();
    DEFAULT_MONO
        .get_or_init(|| load_lazy_family(FontFamilyHint::Monospace))
        .clone()
}

/// Lazily loads the bundled handwritten font (`Excalifont` subsets from `COVALENCE_HANDWRITTEN_FONT_DIR`
/// or system `Excalifont`/`Kalam`/`Caveat`). Zero startup cost until first handwritten math render.
fn global_handwritten_fonts() -> &'static [(u32, Arc<Font>)] {
    static HANDWRITTEN_FONTS: OnceLock<Vec<(u32, Arc<Font>)>> = OnceLock::new();
    HANDWRITTEN_FONTS
        .get_or_init(|| {
            let mut loaded: Vec<(u32, Arc<Font>)> = Vec::new();
            let mut dirs: Vec<PathBuf> = Vec::new();
            if let Ok(d) = std::env::var("COVALENCE_HANDWRITTEN_FONT_DIR") {
                for part in d.split(':') {
                    let p = PathBuf::from(part.trim());
                    if p.is_dir() {
                        dirs.push(p);
                    }
                }
            }
            if let Ok(d) = std::env::var("COVALENCE_FONT_DIR") {
                let p = PathBuf::from(d.trim());
                if p.is_dir() {
                    dirs.push(p);
                }
            }
            for dir in dirs {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut paths: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        let name = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        (name.ends_with(".ttf") || name.ends_with(".otf"))
                            && (name.contains("excalifont")
                                || name.contains("virgil")
                                || name.contains("kalam")
                                || name.contains("caveat")
                                || name.contains("hand"))
                    })
                    .collect();
                // Sort largest subset first so ASCII/Latin (`~62 KB`) is checked first in O(1)!
                paths.sort_by(|a, b| {
                    let sa = fs::metadata(a).map_or(0, |m| m.len());
                    let sb = fs::metadata(b).map_or(0, |m| m.len());
                    sb.cmp(&sa)
                });
                for p in paths {
                    if let Some((fid, font)) = load_shared_font_file(&p, 0) {
                        loaded.push((fid, font));
                    }
                }
                if !loaded.is_empty() {
                    return loaded;
                }
            }
            // Fallback to fontconfig if env dir wasn't configured
            for fam in ["Excalifont", "Virgil", "Kalam", "Caveat", "Comic Neue"] {
                if let Some(font) = fc_match_font(fam) {
                    loaded.push((FALLBACK_FONT_ID - 1, Arc::new(font)));
                    break;
                }
            }
            loaded
        })
        .as_slice()
}

struct StyledFamilySlots {
    /// Indexed by `((bold as usize) << 1) | (italic as usize)`.
    /// Outer `Option` = whether resolved; inner `Option` = resolved font entry.
    slots: [Option<Option<Arc<StyledFontEntry>>>; 4],
    last_used: u64,
}

struct StyledFontCache {
    by_family: HashMap<String, StyledFamilySlots>,
    last_fam: String,
    last_style: usize,
    last_hit: Option<Option<Arc<StyledFontEntry>>>,
    tick: u64,
}

impl StyledFontCache {
    fn new() -> Self {
        Self {
            by_family: HashMap::new(),
            last_fam: String::new(),
            last_style: usize::MAX,
            last_hit: None,
            tick: 0,
        }
    }

    #[inline]
    fn get_family_slot_ref(
        &mut self,
        fam_name: &str,
        style_idx: usize,
    ) -> Option<Option<&StyledFontEntry>> {
        if !(self.last_style == style_idx && self.last_fam == fam_name && self.last_hit.is_some()) {
            let entry = self.by_family.get_mut(fam_name)?;
            let hit = entry.slots[style_idx].as_ref()?.clone();
            self.tick = self.tick.wrapping_add(1);
            entry.last_used = self.tick;
            self.last_fam.clear();
            self.last_fam.push_str(fam_name);
            self.last_style = style_idx;
            self.last_hit = Some(hit);
        }
        self.last_hit.as_ref().map(|h| h.as_deref())
    }

    #[inline]
    fn get_family_slot(
        &mut self,
        fam_name: &str,
        style_idx: usize,
    ) -> Option<Option<Arc<StyledFontEntry>>> {
        if self.last_style == style_idx && self.last_fam == fam_name {
            if let Some(hit) = self.last_hit.as_ref() {
                return Some(hit.clone());
            }
        }
        let entry = self.by_family.get_mut(fam_name)?;
        let hit = entry.slots[style_idx].as_ref()?;
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        self.last_fam.clear();
        self.last_fam.push_str(fam_name);
        self.last_style = style_idx;
        self.last_hit = Some(hit.clone());
        Some(hit.clone())
    }

    fn insert_family_slot(
        &mut self,
        fam_name: &str,
        style_idx: usize,
        resolved: Option<Arc<StyledFontEntry>>,
    ) {
        if self.by_family.len() >= STYLED_FAMILY_CACHE_LIMIT
            && !self.by_family.contains_key(fam_name)
        {
            let mut ticks: Vec<u64> = self.by_family.values().map(|v| v.last_used).collect();
            let mid = ticks.len() / 2;
            let (_, &mut cutoff, _) = ticks.select_nth_unstable(mid);
            self.by_family.retain(|_, v| v.last_used > cutoff);
            self.last_style = usize::MAX;
            self.last_hit = None;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.last_fam.clear();
        self.last_fam.push_str(fam_name);
        self.last_style = style_idx;
        self.last_hit = Some(resolved.clone());
        if let Some(entry) = self.by_family.get_mut(fam_name) {
            entry.slots[style_idx] = Some(resolved);
            entry.last_used = tick;
        } else {
            let mut slots = [None, None, None, None];
            slots[style_idx] = Some(resolved);
            self.by_family.insert(
                fam_name.to_string(),
                StyledFamilySlots {
                    slots,
                    last_used: tick,
                },
            );
        }
    }
}

/// System TTF/OTF font atlas with eager Sans and lazy Serif/Monospace slots, lazy CJK/Unicode
/// fallback font loading (zero cold-start cost for ASCII/Latin), lazy native system font
/// family & Bold/Italic variant resolution, a glyph raster cache,
/// and a built-in 5x7 ASCII bitmap fallback so text always renders even in fontless sandboxes.
pub struct FontAtlas {
    sans: Option<Arc<Font>>,
    serif: OnceLock<Option<Arc<Font>>>,
    mono: OnceLock<Option<Arc<Font>>>,
    fallback_fonts: Mutex<Vec<Font>>,
    tried_blocks: Mutex<HashSet<u32>>,
    styled_fonts: Mutex<StyledFontCache>,
    installed_families: Mutex<Option<Vec<String>>>,
    cache: Mutex<GlyphCache>,
}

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

impl Default for FontAtlas {
    fn default() -> Self {
        Self::new(None)
    }
}

impl FontAtlas {
    /// Discovers system Sans font eagerly and lazy-loads Serif and Monospace on first use,
    /// preferring `user_default_font_path` for Sans if provided. Never panics when no fonts exist.
    pub fn new(user_default_font_path: Option<&Path>) -> Self {
        let sans = user_default_font_path
            .and_then(load_shared_font_path)
            .or_else(global_default_sans);

        Self {
            sans,
            serif: OnceLock::new(),
            mono: OnceLock::new(),
            fallback_fonts: Mutex::new(Vec::new()),
            tried_blocks: Mutex::new(HashSet::new()),
            styled_fonts: Mutex::new(StyledFontCache::new()),
            installed_families: Mutex::new(None),
            cache: Mutex::new(GlyphCache::new()),
        }
    }

    /// Creates an atlas backed exclusively by the built-in 5x7 ASCII bitmap fallback.
    pub fn empty_fallback() -> Self {
        let serif = OnceLock::new();
        let _ = serif.set(None);
        let mono = OnceLock::new();
        let _ = mono.set(None);
        Self {
            sans: None,
            serif,
            mono,
            fallback_fonts: Mutex::new(Vec::new()),
            tried_blocks: Mutex::new(HashSet::new()),
            styled_fonts: Mutex::new(StyledFontCache::new()),
            installed_families: Mutex::new(None),
            cache: Mutex::new(GlyphCache::new()),
        }
    }

    #[inline]
    fn serif_font(&self) -> Option<&Font> {
        self.serif.get_or_init(global_default_serif).as_deref()
    }

    #[inline]
    fn mono_font(&self) -> Option<&Font> {
        self.mono.get_or_init(global_default_mono).as_deref()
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
            "Excalifont".to_string(),
        ];
        for fam in set {
            if !matches!(fam.as_str(), "Sans" | "Serif" | "Monospace" | "Excalifont") {
                out.push(fam);
            }
        }
        if let Ok(mut guard) = self.installed_families.lock() {
            *guard = Some(out.clone());
        }
        out
    }

    /// Lazily resolves a native font face for `(family, custom_family, bold, italic)`,
    /// caching the parsed `Arc<Font>` in memory (deduplicated by `(PathBuf, collection_index)`)
    /// with zero heap allocation on cache hits. Falls back cleanly to synthetic bold/italic flags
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
            && matches!(
                (family, fam_name),
                (FontFamilyHint::Sans, "Sans")
                    | (FontFamilyHint::Serif, "Serif")
                    | (FontFamilyHint::Monospace, "Monospace")
            )
        {
            return None;
        }
        let style_idx = ((bold as usize) << 1) | (italic as usize);
        if let Ok(mut guard) = self.styled_fonts.lock() {
            if let Some(hit) = guard.get_family_slot(fam_name, style_idx) {
                return hit;
            }
        }

        let resolved = self.resolve_native_styled_font_uncached(fam_name, family, bold, italic);
        if let Ok(mut guard) = self.styled_fonts.lock() {
            guard.insert_family_slot(fam_name, style_idx, resolved.clone());
        }
        resolved
    }

    /// Runs `f` with a borrowed `&StyledFontEntry` on cache hit (zero `Arc::clone`, zero heap alloc),
    /// falling back to `resolve_styled_font` only on cache miss.
    #[inline]
    fn with_styled_font<R>(
        &self,
        family: FontFamilyHint,
        custom_family: Option<&str>,
        bold: bool,
        italic: bool,
        f: impl FnOnce(Option<&StyledFontEntry>) -> R,
    ) -> R {
        let fam_name = custom_family
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(match family {
                FontFamilyHint::Sans => "Sans",
                FontFamilyHint::Serif => "Serif",
                FontFamilyHint::Monospace => "Monospace",
            });
        if !bold
            && !italic
            && matches!(
                (family, fam_name),
                (FontFamilyHint::Sans, "Sans")
                    | (FontFamilyHint::Serif, "Serif")
                    | (FontFamilyHint::Monospace, "Monospace")
            )
        {
            return f(None);
        }
        let style_idx = ((bold as usize) << 1) | (italic as usize);
        if let Ok(mut guard) = self.styled_fonts.lock() {
            if let Some(hit) = guard.get_family_slot_ref(fam_name, style_idx) {
                return f(hit);
            }
        }
        let resolved = self.resolve_styled_font(family, custom_family, bold, italic);
        f(resolved.as_deref())
    }

    fn resolve_native_styled_font_uncached(
        &self,
        fam_name: &str,
        family: FontFamilyHint,
        bold: bool,
        italic: bool,
    ) -> Option<Arc<StyledFontEntry>> {
        if fam_name.eq_ignore_ascii_case("Excalifont")
            || fam_name.eq_ignore_ascii_case("Handwritten")
        {
            if let Some((font_id, shared_font)) = global_handwritten_fonts().first() {
                return Some(Arc::new(StyledFontEntry {
                    font_id: *font_id,
                    font: Arc::clone(shared_font),
                    synthetic_bold: bold,
                    synthetic_italic: italic,
                }));
            }
        }
        // Fast path for built-in DejaVu / generic Sans/Serif/Monospace families:
        // 1. Check COVALENCE_FONT_DIR and well-known system dirs directly (zero `fc-match`).
        // 2. If the exact bold/italic TTF is not present locally (e.g. minimal DejaVu package),
        //    reuse the already-loaded base `Arc<Font>` with synthetic bold/italic flags rather than
        //    spawning `fc-match` + re-parsing a second multi-thousand-glyph TTF.
        if let Some(target_family) = builtin_family_hint(fam_name) {
            if let Some(path) = locate_builtin_dejavu_file(target_family, bold, italic) {
                if let Some((font_id, shared_font)) = load_shared_font_file(&path, 0) {
                    return Some(Arc::new(StyledFontEntry {
                        font_id,
                        font: shared_font,
                        synthetic_bold: false,
                        synthetic_italic: false,
                    }));
                }
            }
            let existing_base: Option<Arc<Font>> = match target_family {
                FontFamilyHint::Sans => self.sans.clone(),
                FontFamilyHint::Serif => self.serif.get_or_init(global_default_serif).clone(),
                FontFamilyHint::Monospace => self.mono.get_or_init(global_default_mono).clone(),
            };
            if let Some(base_font) = existing_base {
                return Some(Arc::new(StyledFontEntry {
                    font_id: target_family.to_u8() as u32,
                    font: base_font,
                    synthetic_bold: bold,
                    synthetic_italic: italic,
                }));
            }
        }

        let (path, idx, synthetic_bold, synthetic_italic) =
            locate_native_styled_font_file_fc(fam_name, family, bold, italic)?;
        let (font_id, shared_font) = load_shared_font_file(&path, idx)?;

        Some(Arc::new(StyledFontEntry {
            font_id,
            font: shared_font,
            synthetic_bold,
            synthetic_italic,
        }))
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
            FontFamilyHint::Sans => self
                .sans
                .as_deref()
                .or_else(|| self.serif_font())
                .or_else(|| self.mono_font()),
            FontFamilyHint::Serif => self
                .serif_font()
                .or(self.sans.as_deref())
                .or_else(|| self.mono_font()),
            FontFamilyHint::Monospace => self
                .mono_font()
                .or(self.sans.as_deref())
                .or_else(|| self.serif_font()),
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

    fn rasterize_font_cached(
        &self,
        font_id: u32,
        font: &Font,
        ch: char,
        size_px: f32,
    ) -> Arc<CachedGlyph> {
        let size_tenths = (size_px.max(1.0) * 10.0).round() as u32;
        let key = GlyphKey {
            font_id,
            ch,
            size_tenths,
        };
        if let Ok(mut guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return cached;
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
            guard.insert(key, Arc::clone(&glyph));
        }
        glyph
    }

    #[inline]
    fn rasterize_cached(
        &self,
        family: FontFamilyHint,
        font: &Font,
        ch: char,
        size_px: f32,
    ) -> Arc<CachedGlyph> {
        self.rasterize_font_cached(family.to_u8() as u32, font, ch, size_px)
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
            font_id: FALLBACK_FONT_ID,
            ch,
            size_tenths,
        };
        if let Ok(mut guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return Some(cached);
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

/// Returns `true` if a bundled or system handwritten font (`Excalifont`, etc.) is available.
pub fn has_handwritten_font() -> bool {
    !global_handwritten_fonts().is_empty()
}

/// Returns a stable pointer key for the handwritten font set (for layout caching).
pub fn handwritten_font_cache_ptr() -> usize {
    global_handwritten_fonts()
        .first()
        .map_or(0, |(_, f)| Arc::as_ptr(f) as usize)
}

/// Returns `(ascent, descent, line_height)` in pixels for the bundled handwritten font,
/// falling back to `Serif` metrics when no handwritten font is loaded.
pub fn handwritten_line_metrics(font_atlas: &FontAtlas, size_px: f32) -> (f32, f32, f32) {
    let size = size_px.max(1.0);
    if let Some((_, f)) = global_handwritten_fonts().first() {
        if let Some(lm) = f.horizontal_line_metrics(size) {
            return (lm.ascent, lm.descent, lm.new_line_size.max(size * 1.18));
        }
    }
    font_atlas.line_metrics(FontFamilyHint::Serif, size)
}

/// Measures text width using the bundled handwritten font (`Excalifont` Latin + Greek subsets),
/// seamlessly falling back to `Serif` (DejaVu Serif) for specialized math symbols (`∫`, `∞`, `≤`, etc.).
pub fn measure_handwritten_text_width(font_atlas: &FontAtlas, text: &str, size_px: f32) -> f32 {
    let size = size_px.max(1.0);
    let hw_fonts = global_handwritten_fonts();
    if hw_fonts.is_empty() {
        return measure_text_width(font_atlas, FontFamilyHint::Serif, text, size);
    }
    let mut sum = 0.0_f32;
    for ch in text.chars() {
        if ch == ' ' {
            sum += hw_fonts[0].1.metrics(' ', size).advance_width;
            continue;
        }
        let mut found = false;
        for (_, f) in hw_fonts {
            let gidx = f.lookup_glyph_index(ch);
            if gidx != 0 {
                sum += f.metrics_indexed(gidx, size).advance_width;
                found = true;
                break;
            }
        }
        if !found {
            if let Some(sf) = font_atlas.font(FontFamilyHint::Serif) {
                let gidx = sf.lookup_glyph_index(ch);
                if gidx != 0 {
                    sum += sf.metrics_indexed(gidx, size).advance_width;
                } else {
                    sum += font_atlas
                        .measure_fallback_char(ch, size)
                        .unwrap_or_else(|| 6.0 * (size / 7.0).max(1.0));
                }
            } else {
                sum += 6.0 * (size / 7.0).max(1.0);
            }
        }
    }
    sum
}

/// Renders text using the bundled handwritten font (`Excalifont` Latin + Greek subsets),
/// falling back cleanly to `Serif` for specialized math operators (`∫`, `∞`, `≤`, `≥`, `≠`, `∂`).
pub fn draw_handwritten_text_rgba(
    pixmap: &mut PixmapMut<'_>,
    font_atlas: &FontAtlas,
    text: &str,
    x: f32,
    baseline_y: f32,
    size_px: f32,
    color: [u8; 4],
) {
    let hw_fonts = global_handwritten_fonts();
    if hw_fonts.is_empty() {
        draw_text_rgba(
            pixmap,
            font_atlas,
            FontFamilyHint::Serif,
            text,
            x,
            baseline_y,
            size_px,
            color,
        );
        return;
    }
    if color[3] == 0 {
        return;
    }
    let size = size_px.max(1.0);
    let size_tenths = (size * 10.0).round() as u32;
    let baseline_iy = baseline_y.round() as i32;
    let mut pen_x = x;

    for ch in text.chars() {
        if ch == ' ' {
            pen_x += hw_fonts[0].1.metrics(' ', size).advance_width;
            continue;
        }
        let mut chosen: Option<(u32, &Font)> = None;
        for (fid, f) in hw_fonts {
            if f.lookup_glyph_index(ch) != 0 {
                chosen = Some((*fid, f.as_ref()));
                break;
            }
        }
        if let Some((font_id, font)) = chosen {
            let key = GlyphKey {
                font_id,
                ch,
                size_tenths,
            };
            let hit_adv = if let Ok(mut guard) = font_atlas.cache.lock() {
                guard.get_ref(&key).map(|cached| {
                    let gx = pen_x.round() as i32 + cached.xmin;
                    let gy = baseline_iy - cached.height as i32 - cached.ymin;
                    blit_coverage(
                        pixmap,
                        gx,
                        gy,
                        cached.width,
                        cached.height,
                        &cached.bitmap,
                        color,
                    );
                    cached.advance_width
                })
            } else {
                None
            };
            if let Some(adv) = hit_adv {
                pen_x += adv;
            } else {
                let glyph = font_atlas.rasterize_font_cached(font_id, font, ch, size);
                let gx = pen_x.round() as i32 + glyph.xmin;
                let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
                blit_coverage(pixmap, gx, gy, glyph.width, glyph.height, &glyph.bitmap, color);
                pen_x += glyph.advance_width;
            }
        } else {
            // Fallback to Serif (with Unicode fallback) for specialized math symbols (`∫`, `∞`, `≤`, etc.)
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            draw_text_rgba(
                pixmap,
                font_atlas,
                FontFamilyHint::Serif,
                s,
                pen_x,
                baseline_y,
                size,
                color,
            );
            pen_x += measure_text_width(font_atlas, FontFamilyHint::Serif, s, size);
        }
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
        Some(f) => {
            let mut sum = 0.0_f32;
            for ch in text.chars() {
                let gidx = f.lookup_glyph_index(ch);
                if gidx != 0 || ch == ' ' {
                    sum += f.metrics_indexed(gidx, size).advance_width;
                } else {
                    sum += font_atlas
                        .measure_fallback_char(ch, size)
                        .unwrap_or_else(|| 6.0 * (size / 7.0).max(1.0));
                }
            }
            sum
        }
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
        // Stream tokens preserving whitespace runs with zero intermediate Vec allocation.
        let bytes = paragraph.as_bytes();
        let mut start = 0;
        let mut current = String::new();
        let mut current_w = 0.0_f32;
        while start < bytes.len() {
            let is_ws = bytes[start] == b' ' || bytes[start] == b'\t';
            let mut end = start + 1;
            while end < bytes.len() && ((bytes[end] == b' ' || bytes[end] == b'\t') == is_ws) {
                end += 1;
            }
            let tok = &paragraph[start..end];
            start = end;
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
        let font_id = family.to_u8() as u32;
        let size_tenths = (size * 10.0).round() as u32;
        let baseline_iy = baseline_y.round() as i32;
        // Acquire glyph cache lock once for the entire string; only unlock on rare cache miss.
        let mut guard_opt = font_atlas.cache.lock().ok();
        for ch in text.chars() {
            let key = GlyphKey {
                font_id,
                ch,
                size_tenths,
            };
            if let Some(guard) = guard_opt.as_mut() {
                if let Some(cached) = guard.get_ref(&key) {
                    let gx = pen_x.round() as i32 + cached.xmin;
                    let gy = baseline_iy - cached.height as i32 - cached.ymin;
                    blit_coverage(
                        pixmap,
                        gx,
                        gy,
                        cached.width,
                        cached.height,
                        &cached.bitmap,
                        color,
                    );
                    pen_x += cached.advance_width;
                    continue;
                }
            }
            // Cache miss: drop lock while rasterizing or probing fallback
            drop(guard_opt);
            if font.lookup_glyph_index(ch) == 0 && ch != ' ' {
                if let Some(glyph) = font_atlas.rasterize_fallback_cached(ch, size) {
                    let gx = pen_x.round() as i32 + glyph.xmin;
                    let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
                    blit_coverage(pixmap, gx, gy, glyph.width, glyph.height, &glyph.bitmap, color);
                    pen_x += glyph.advance_width;
                } else {
                    draw_bitmap_char(pixmap, ch, pen_x, baseline_y, size, color);
                    pen_x += 6.0 * (size / 7.0).max(1.0);
                }
            } else {
                let glyph = font_atlas.rasterize_font_cached(font_id, font, ch, size);
                let gx = pen_x.round() as i32 + glyph.xmin;
                let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
                blit_coverage(pixmap, gx, gy, glyph.width, glyph.height, &glyph.bitmap, color);
                pen_x += glyph.advance_width;
            }
            guard_opt = font_atlas.cache.lock().ok();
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
    if let Some(w) = font_atlas.with_styled_font(family, custom_family, bold, italic, |entry_opt| {
        let entry = entry_opt?;
        let gidx = entry.font.lookup_glyph_index(ch);
        if gidx != 0 || ch == ' ' {
            let adv = entry.font.metrics_indexed(gidx, size).advance_width;
            Some(if entry.synthetic_bold {
                adv + (size * 0.045).clamp(0.4, 1.4)
            } else {
                adv
            })
        } else {
            None
        }
    }) {
        return w;
    }
    if let Some(f) = font_atlas.font(family) {
        let gidx = f.lookup_glyph_index(ch);
        if gidx != 0 || ch == ' ' {
            let adv = f.metrics_indexed(gidx, size).advance_width;
            return if bold {
                adv + (size * 0.045).clamp(0.4, 1.4)
            } else {
                adv
            };
        }
        if let Some(fb_w) = font_atlas.measure_fallback_char(ch, size) {
            return if bold {
                fb_w + (size * 0.045).clamp(0.4, 1.4)
            } else {
                fb_w
            };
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

    let size_tenths = (size * 10.0).round() as u32;
    let baseline_iy = baseline_y.round() as i32;
    let x_round = x.round() as i32;

    // Fast path: resolve styled font + hit glyph cache with zero Arc clones & zero allocations.
    let styled_fast = font_atlas.with_styled_font(family, custom_family, bold, italic, |entry_opt| {
        let entry = entry_opt?;
        let key = GlyphKey {
            font_id: entry.font_id,
            ch,
            size_tenths,
        };
        if let Ok(mut guard) = font_atlas.cache.lock() {
            if let Some(glyph) = guard.get_ref(&key) {
                let gx = x_round + glyph.xmin;
                let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
                blit_coverage_styled(
                    pixmap,
                    gx,
                    gy,
                    glyph.width,
                    glyph.height,
                    &glyph.bitmap,
                    color,
                    entry.synthetic_bold,
                    entry.synthetic_italic,
                    baseline_iy,
                );
                let adv = if entry.synthetic_bold {
                    glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
                } else {
                    glyph.advance_width
                };
                return Some(Ok(adv));
            }
        }
        if entry.font.lookup_glyph_index(ch) != 0 || ch == ' ' {
            Some(Err((
                entry.font_id,
                Arc::clone(&entry.font),
                entry.synthetic_bold,
                entry.synthetic_italic,
            )))
        } else {
            None
        }
    });

    match styled_fast {
        Some(Ok(adv)) => return adv,
        Some(Err((font_id, font, syn_bold, syn_italic))) => {
            let glyph = font_atlas.rasterize_font_cached(font_id, &font, ch, size);
            let gx = x_round + glyph.xmin;
            let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
            blit_coverage_styled(
                pixmap,
                gx,
                gy,
                glyph.width,
                glyph.height,
                &glyph.bitmap,
                color,
                syn_bold,
                syn_italic,
                baseline_iy,
            );
            return if syn_bold {
                glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
            } else {
                glyph.advance_width
            };
        }
        None => {}
    }

    if let Some(font) = font_atlas.font(family) {
        let key = GlyphKey {
            font_id: family.to_u8() as u32,
            ch,
            size_tenths,
        };
        if let Ok(mut guard) = font_atlas.cache.lock() {
            if let Some(glyph) = guard.get_ref(&key) {
                let gx = x_round + glyph.xmin;
                let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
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
                    baseline_iy,
                );
                return if bold {
                    glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
                } else {
                    glyph.advance_width
                };
            }
        }
        if font.lookup_glyph_index(ch) != 0 || ch == ' ' {
            let glyph = font_atlas.rasterize_cached(family, font, ch, size);
            let gx = x_round + glyph.xmin;
            let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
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
                baseline_iy,
            );
            return if bold {
                glyph.advance_width + (size * 0.045).clamp(0.4, 1.4)
            } else {
                glyph.advance_width
            };
        }
        if let Some(glyph) = font_atlas.rasterize_fallback_cached(ch, size) {
            let gx = x_round + glyph.xmin;
            let gy = baseline_iy - glyph.height as i32 - glyph.ymin;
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
                baseline_iy,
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

    draw_bitmap_char(pixmap, ch, x, baseline_y, size, color);
    6.0 * (size / 7.0).max(1.0)
}

#[inline(always)]
fn div255(x: u32) -> u32 {
    ((x + 128) * 257) >> 16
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
    let row_start = (-gy).max(0) as usize;
    let row_end = (ph - gy).clamp(0, gh as i32) as usize;
    if row_start >= row_end {
        return;
    }

    let data = pixmap.data_mut();
    let cr = color[0] as u32;
    let cg = color[1] as u32;
    let cb = color[2] as u32;
    let ca = color[3] as u32;
    let pw_usize = pw as usize;
    let eff_gw = if synthetic_bold { gw + 1 } else { gw };

    for row in row_start..row_end {
        let py = gy + row as i32;
        let slant_dx = if synthetic_italic {
            let dy = baseline_iy - py;
            (dy * 56 + if dy >= 0 { 128 } else { -128 }) / 256
        } else {
            0
        };
        let row_x0 = gx + slant_dx;
        let col_start = (-row_x0).max(0) as usize;
        let col_end = (pw - row_x0).clamp(0, eff_gw as i32) as usize;
        if col_start >= col_end {
            continue;
        }
        let row_offset = row * gw;
        let dst_row = py as usize * pw_usize;
        let mut prev_cov = if synthetic_bold && col_start > 0 {
            bitmap[row_offset + col_start - 1] as u32
        } else {
            0
        };
        for col in col_start..col_end {
            let cur_cov = if col < gw {
                bitmap[row_offset + col] as u32
            } else {
                0
            };
            let cov = if synthetic_bold {
                let c = cur_cov + prev_cov - div255(cur_cov * prev_cov);
                prev_cov = cur_cov;
                c
            } else {
                cur_cov
            };
            if cov == 0 {
                continue;
            }
            let src_a = if ca == 255 { cov } else { div255(cov * ca) };
            if src_a == 0 {
                continue;
            }
            let px = (row_x0 + col as i32) as usize;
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
                data[idx] = div255(cr * src_a + dr * inv_a) as u8;
                data[idx + 1] = div255(cg * src_a + dg * inv_a) as u8;
                data[idx + 2] = div255(cb * src_a + db * inv_a) as u8;
                data[idx + 3] = (src_a + div255(da * inv_a)).min(255) as u8;
            }
        }
    }
}

#[inline]
fn builtin_family_hint(fam_name: &str) -> Option<FontFamilyHint> {
    match fam_name {
        "Sans" | "DejaVu Sans" => Some(FontFamilyHint::Sans),
        "Serif" | "DejaVu Serif" => Some(FontFamilyHint::Serif),
        "Monospace" | "DejaVu Sans Mono" => Some(FontFamilyHint::Monospace),
        _ => None,
    }
}

fn locate_builtin_dejavu_file(
    target_family: FontFamilyHint,
    bold: bool,
    italic: bool,
) -> Option<PathBuf> {
    let fname = match (target_family, bold, italic) {
        (FontFamilyHint::Sans, false, false) => "DejaVuSans.ttf",
        (FontFamilyHint::Sans, true, true) => "DejaVuSans-BoldOblique.ttf",
        (FontFamilyHint::Sans, true, false) => "DejaVuSans-Bold.ttf",
        (FontFamilyHint::Sans, false, true) => "DejaVuSans-Oblique.ttf",
        (FontFamilyHint::Serif, false, false) => "DejaVuSerif.ttf",
        (FontFamilyHint::Serif, true, true) => "DejaVuSerif-BoldItalic.ttf",
        (FontFamilyHint::Serif, true, false) => "DejaVuSerif-Bold.ttf",
        (FontFamilyHint::Serif, false, true) => "DejaVuSerif-Italic.ttf",
        (FontFamilyHint::Monospace, false, false) => "DejaVuSansMono.ttf",
        (FontFamilyHint::Monospace, true, true) => "DejaVuSansMono-BoldOblique.ttf",
        (FontFamilyHint::Monospace, true, false) => "DejaVuSansMono-Bold.ttf",
        (FontFamilyHint::Monospace, false, true) => "DejaVuSansMono-Oblique.ttf",
    };
    if let Ok(font_dir) = std::env::var("COVALENCE_FONT_DIR") {
        let p = Path::new(&font_dir).join(fname);
        if p.is_file() {
            return Some(p);
        }
    }
    const SYSTEM_DEJAVU_DIRS: &[&str] = &[
        "/run/current-system/sw/share/X11/fonts",
        "/usr/share/fonts/truetype/dejavu",
        "/usr/share/fonts/TTF",
    ];
    for dir in SYSTEM_DEJAVU_DIRS {
        let p = Path::new(dir).join(fname);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn locate_native_styled_font_file_fc(
    fam_name: &str,
    family: FontFamilyHint,
    bold: bool,
    italic: bool,
) -> Option<(PathBuf, u32, bool, bool)> {
    // Native fontconfig resolution (`fc-match`) for any other installed system font & style
    let _ = family;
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
    let got_bold = weight >= 180 || path_str.to_ascii_lowercase().contains("bold");
    let got_italic = slant > 0
        || path_str.to_ascii_lowercase().contains("italic")
        || path_str.to_ascii_lowercase().contains("oblique");
    Some((
        PathBuf::from(path_str),
        idx,
        bold && !got_bold,
        italic && !got_italic,
    ))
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
        let row_slice = &bitmap[row * gw..row * gw + gw];
        let dst_row = py * pw_usize;
        for col in col_start..col_end {
            let cov = row_slice[col] as u32;
            if cov == 0 {
                continue;
            }
            let src_a = if ca == 255 { cov } else { div255(cov * ca) };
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
                data[idx] = div255(cr * src_a + dr * inv_a) as u8;
                data[idx + 1] = div255(cg * src_a + dg * inv_a) as u8;
                data[idx + 2] = div255(cb * src_a + db * inv_a) as u8;
                data[idx + 3] = (src_a + div255(da * inv_a)).min(255) as u8;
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

#[inline]
fn default_font_settings(collection_index: u32) -> FontSettings {
    FontSettings {
        collection_index,
        scale: 20.0,
        load_substitutions: false,
    }
}

fn load_lazy_family(family: FontFamilyHint) -> Option<Arc<Font>> {
    let (dejavu_name, candidates) = match family {
        FontFamilyHint::Sans => ("DejaVuSans.ttf", SANS_CANDIDATES),
        FontFamilyHint::Serif => ("DejaVuSerif.ttf", SERIF_CANDIDATES),
        FontFamilyHint::Monospace => ("DejaVuSansMono.ttf", MONO_CANDIDATES),
    };
    if let Ok(font_dir) = std::env::var("COVALENCE_FONT_DIR") {
        if let Some(font) = load_shared_font_path(&Path::new(&font_dir).join(dejavu_name)) {
            return Some(font);
        }
    }
    if let Some(font) = candidates
        .iter()
        .find_map(|p| load_shared_font_path(Path::new(p)))
    {
        return Some(font);
    }
    scan_user_font_dirs_for(family)
}

fn scan_user_font_dirs_for(target: FontFamilyHint) -> Option<Arc<Font>> {
    let home = std::env::var_os("HOME")?;
    let h = PathBuf::from(home);
    let search_dirs = [h.join(".local/share/fonts"), h.join(".fonts")];
    let mut budget = 64usize;
    let mut found: Option<Arc<Font>> = None;
    for dir in &search_dirs {
        if found.is_some() || budget == 0 {
            break;
        }
        if dir.is_dir() {
            scan_font_dir_single(dir, 0, &mut budget, target, &mut found);
        }
    }
    found
}

fn scan_font_dir_single(
    dir: &Path,
    depth: u8,
    budget: &mut usize,
    target: FontFamilyHint,
    found: &mut Option<Arc<Font>>,
) {
    if depth > 2 || *budget == 0 || found.is_some() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if *budget == 0 || found.is_some() {
            return;
        }
        *budget -= 1;
        let path = entry.path();
        if path.is_dir() {
            scan_font_dir_single(&path, depth + 1, budget, target, found);
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let low = fname.to_ascii_lowercase();
        if classify_font_filename(&low) == Some(target) {
            *found = load_shared_font_path(&path);
        }
    }
}

fn load_font_file_index(path: &Path, collection_index: u32) -> Option<Font> {
    let bytes = fs::read(path).ok()?;
    Font::from_bytes(bytes, default_font_settings(collection_index)).ok()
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
