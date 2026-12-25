use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// RGBA `[u8; 4]` color palette resolved from GTK4/GTK3 CSS tokens without linking `libgtk-4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub window_bg: [u8; 4],
    pub canvas_bg: [u8; 4],
    pub page_shadow: [u8; 4],
    pub fg: [u8; 4],
    pub fg_muted: [u8; 4],
    pub surface: [u8; 4],
    pub accent: [u8; 4],
    pub accent_tint: [u8; 4],
    pub border: [u8; 4],
    pub statusline_bg: [u8; 4],
    pub statusline_fg: [u8; 4],
    pub warning: [u8; 4],
    pub error: [u8; 4],
    pub field_focus_bg: [u8; 4],
    pub field_focus_border: [u8; 4],
    pub proposal_tint: [u8; 4],
    pub proposal_underline: [u8; 4],
    pub selection_fill: [u8; 4],
    pub selection_border: [u8; 4],
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark_default()
    }
}

impl Theme {
    /// Crisp Adwaita-inspired dark fallback palette (50% transparent canvas background).
    pub fn dark_default() -> Self {
        let accent = [53, 132, 228, 255];
        let window_bg = [30, 30, 30, 255];
        Self {
            window_bg,
            canvas_bg: with_alpha(window_bg, 128),
            page_shadow: [0, 0, 0, 120],
            fg: [238, 238, 236, 255],
            fg_muted: [164, 164, 170, 255],
            surface: [45, 45, 49, 255],
            accent,
            accent_tint: with_alpha(accent, 48),
            border: [72, 72, 78, 255],
            statusline_bg: [26, 26, 29, 255],
            statusline_fg: [228, 228, 232, 255],
            warning: [245, 194, 17, 255],
            error: [224, 27, 36, 255],
            field_focus_bg: with_alpha(accent, 32),
            field_focus_border: accent,
            proposal_tint: with_alpha(accent, 44),
            proposal_underline: accent,
            selection_fill: with_alpha(accent, 42),
            selection_border: with_alpha(accent, 220),
        }
    }

    /// Crisp Adwaita-inspired light fallback palette (50% transparent canvas background).
    pub fn light_default() -> Self {
        let accent = [53, 132, 228, 255];
        let window_bg = [246, 245, 244, 255];
        Self {
            window_bg,
            canvas_bg: with_alpha(window_bg, 128),
            page_shadow: [0, 0, 0, 72],
            fg: [36, 36, 38, 255],
            fg_muted: [108, 108, 114, 255],
            surface: [255, 255, 255, 255],
            accent,
            accent_tint: with_alpha(accent, 38),
            border: [200, 199, 204, 255],
            statusline_bg: [235, 234, 238, 255],
            statusline_fg: [36, 36, 38, 255],
            warning: [198, 120, 0, 255],
            error: [192, 28, 40, 255],
            field_focus_bg: with_alpha(accent, 28),
            field_focus_border: accent,
            proposal_tint: with_alpha(accent, 38),
            proposal_underline: [28, 113, 216, 255],
            selection_fill: with_alpha(accent, 38),
            selection_border: with_alpha(accent, 210),
        }
    }

    /// Returns `true` when the primary window background is perceptually dark.
    pub fn is_dark(&self) -> bool {
        luminance(self.window_bg) < 0.5
    }

    /// Loads a `Theme` for the requested `ThemeMode` (`AutoGtk`, `Dark`, or `Light`).
    pub fn load_for_mode(mode: crate::app::ThemeMode) -> Self {
        match mode {
            crate::app::ThemeMode::AutoGtk => Self::load_system(),
            crate::app::ThemeMode::Dark => Self::dark_default(),
            crate::app::ThemeMode::Light => Self::light_default(),
        }
    }

    /// Paper background color used in Invert-Paper dark reading mode: adapts directly to ANY
    /// dark GTK color scheme's surface/window background, or falls back to a clean dark charcoal
    /// when the current UI theme is light.
    pub fn paper_dark_bg(&self) -> [u8; 4] {
        if self.is_dark() {
            [self.surface[0], self.surface[1], self.surface[2], 255]
        } else {
            [28, 28, 32, 255]
        }
    }

    /// Foreground ink/text color used in Invert-Paper dark reading mode.
    pub fn paper_dark_fg(&self) -> [u8; 4] {
        if self.is_dark() {
            [self.fg[0], self.fg[1], self.fg[2], 255]
        } else {
            [232, 232, 236, 255]
        }
    }

    /// Updates `canvas_bg` opacity (0.0 = fully transparent, 1.0 = opaque) while preserving
    /// the imported `window_bg` RGB color (e.g. `palette.bg` from GTK4 CSS).
    pub fn set_canvas_alpha(&mut self, alpha: f32) {
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.canvas_bg = with_alpha(self.window_bg, a);
    }

    /// Reads GTK4/GTK3 CSS color tokens and `settings.ini` dark-theme preference from the user's
    /// config and `/etc/xdg`. Never links `libgtk-4` and never panics if files are missing.
    pub fn load_system() -> Self {
        let mut config_roots: Vec<PathBuf> = Vec::new();
        if let Some(dir) = dirs::config_dir() {
            config_roots.push(dir);
        } else if let Some(home) = std::env::var_os("HOME") {
            config_roots.push(PathBuf::from(home).join(".config"));
        }

        let mut prefer_dark: Option<bool> = None;
        for rel in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
            if prefer_dark.is_some() {
                break;
            }
            for root in &config_roots {
                if let Ok(contents) = fs::read_to_string(root.join(rel)) {
                    if let Some(pref) = parse_settings_prefer_dark(&contents) {
                        prefer_dark = Some(pref);
                        break;
                    }
                }
            }
        }
        if prefer_dark.is_none() {
            if let Ok(gtk_theme) = std::env::var("GTK_THEME") {
                let low = gtk_theme.to_ascii_lowercase();
                if low.ends_with(":dark") || low.contains("-dark") || low.contains("dark") {
                    prefer_dark = Some(true);
                } else if low.ends_with(":light") || low.contains("-light") {
                    prefer_dark = Some(false);
                }
            }
        }

        // Lowest priority first so `~/.config/gtk-4.0/gtk.css` wins on duplicate token names.
        let mut css_paths: Vec<PathBuf> = vec![PathBuf::from("/etc/xdg/gtk-4.0/gtk.css")];
        for root in config_roots.iter().rev() {
            css_paths.push(root.join("gtk-3.0/gtk.css"));
        }
        for root in config_roots.iter().rev() {
            css_paths.push(root.join("gtk-4.0/gtk.css"));
        }

        let mut owned_css: Vec<String> = Vec::new();
        for path in css_paths {
            if let Ok(content) = fs::read_to_string(path) {
                owned_css.push(content);
            }
        }
        let slices: Vec<&str> = owned_css.iter().map(String::as_str).collect();
        Self::from_gtk_css(&slices, prefer_dark)
    }

    /// Builds a `Theme` from ordered CSS layers (later layers override earlier ones) and an
    /// optional `prefer_dark` flag.
    pub fn from_gtk_css(css_layers: &[&str], prefer_dark: Option<bool>) -> Self {
        let mut defs: HashMap<String, String> = HashMap::new();
        for css in css_layers {
            parse_gtk_css_colors_into(css, &mut defs);
        }

        let window_bg_opt = pick_color(
            &defs,
            &["window_bg_color", "theme_bg_color", "theme_base_color"],
        );

        let use_dark = match (prefer_dark, window_bg_opt) {
            (Some(flag), _) => flag,
            (None, Some(bg)) => luminance(bg) < 0.5,
            (None, None) => true,
        };

        let mut theme = if use_dark {
            Self::dark_default()
        } else {
            Self::light_default()
        };

        if let Some(bg) = window_bg_opt {
            theme.window_bg = opaque(bg);
            // Match translucent terminal aesthetic (50% alpha by default) using exact GTK4 `window_bg_color`.
            let alpha = if bg[3] < 255 { bg[3] } else { 128 };
            theme.canvas_bg = with_alpha(theme.window_bg, alpha);
        }

        if let Some(fg) = pick_color(
            &defs,
            &["window_fg_color", "theme_fg_color", "theme_text_color"],
        ) {
            theme.fg = opaque(fg);
            theme.fg_muted = mix_rgb(theme.fg, theme.window_bg, 0.35);
        }

        if let Some(surface) = pick_color(
            &defs,
            &[
                "view_bg_color",
                "card_bg_color",
                "popover_bg_color",
                "theme_base_color",
                "headerbar_bg_color",
            ],
        ) {
            theme.surface = opaque(surface);
        } else {
            theme.surface = if use_dark {
                shade_rgb(theme.window_bg, 1.24)
            } else {
                [255, 255, 255, 255]
            };
        }

        if let Some(accent) = pick_color(
            &defs,
            &["accent_bg_color", "accent_color", "theme_selected_bg_color"],
        ) {
            theme.accent = opaque(accent);
            theme.accent_tint = with_alpha(theme.accent, if use_dark { 52 } else { 38 });
            theme.field_focus_bg = with_alpha(theme.accent, if use_dark { 36 } else { 28 });
            theme.field_focus_border = theme.accent;
            theme.proposal_tint = with_alpha(theme.accent, if use_dark { 46 } else { 40 });
            theme.proposal_underline = theme.accent;
            theme.selection_fill = with_alpha(theme.accent, 42);
            theme.selection_border = with_alpha(theme.accent, 220);
        }

        if let Some(border) = pick_color(&defs, &["borders", "headerbar_border_color"]) {
            theme.border = opaque(border);
        } else {
            theme.border = mix_rgb(theme.window_bg, theme.fg, 0.22);
        }

        if let Some(sb_bg) = pick_color(
            &defs,
            &["headerbar_bg_color", "window_bg_color", "theme_bg_color"],
        ) {
            theme.statusline_bg = opaque(sb_bg);
        }
        if let Some(sb_fg) = pick_color(
            &defs,
            &["headerbar_fg_color", "window_fg_color", "theme_fg_color"],
        ) {
            theme.statusline_fg = opaque(sb_fg);
        } else {
            theme.statusline_fg = contrast_text(theme.statusline_bg);
        }

        if let Some(warn) = pick_color(&defs, &["warning_color", "warning_bg_color"]) {
            theme.warning = opaque(warn);
        }
        if let Some(err) = pick_color(&defs, &["error_color", "error_bg_color"]) {
            theme.error = opaque(err);
        }

        theme
    }
}

/// Parses `gtk-application-prefer-dark-theme` from a GTK `settings.ini` file.
pub fn parse_settings_prefer_dark(ini: &str) -> Option<bool> {
    for raw_line in ini.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[')
        {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("gtk-application-prefer-dark-theme") {
            let v = val.trim().to_ascii_lowercase();
            return match v.as_str() {
                "1" | "true" | "yes" => Some(true),
                "0" | "false" | "no" => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// Extracts `@define-color <name> <value>;` declarations from GTK CSS, stripping comments.
pub fn parse_gtk_css_colors(css: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    parse_gtk_css_colors_into(css, &mut map);
    map
}

fn parse_gtk_css_colors_into(css: &str, map: &mut HashMap<String, String>) {
    let needle = "@define-color";
    if !css.contains(needle) {
        return;
    }
    let stripped = strip_css_comments(css);
    let mut rest = stripped.as_ref();

    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        let Some(semi) = after.find(';') else {
            break;
        };
        let decl = after[..semi].trim();
        let mut parts = decl.splitn(2, char::is_whitespace);
        if let (Some(name), Some(value)) = (parts.next(), parts.next()) {
            let name = name.trim();
            let value = value.trim();
            if !name.is_empty() && !value.is_empty() {
                map.insert(name.to_string(), value.to_string());
            }
        }
        rest = &after[semi + 1..];
    }
}

/// Resolves a named `@define-color` token with `@alias` indirection and cycle protection.
pub fn resolve_color(name: &str, defs: &HashMap<String, String>) -> Option<[u8; 4]> {
    let raw = defs.get(name)?;
    parse_color_expr(raw, defs, 0)
}

/// Parses a single GTK CSS color expression (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`, `rgb(...)`,
/// `rgba(...)`, `@alias`, `alpha(...)`, `shade(...)`, `mix(...)`).
pub fn parse_color_value(expr: &str) -> Option<[u8; 4]> {
    let empty = HashMap::new();
    parse_color_expr(expr, &empty, 0)
}

fn pick_color(defs: &HashMap<String, String>, names: &[&str]) -> Option<[u8; 4]> {
    for &name in names {
        if let Some(c) = resolve_color(name, defs) {
            return Some(c);
        }
    }
    None
}

fn strip_css_comments(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i + 1 < len {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            break;
        }
        i += 1;
    }
    if i + 1 >= len {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(len);
    out.push_str(&input[..i]);
    while i < len {
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push(' ');
        }
        let chunk_start = i;
        while i < len {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                break;
            }
            i += 1;
        }
        if chunk_start < i {
            out.push_str(&input[chunk_start..i]);
        }
    }
    Cow::Owned(out)
}

fn parse_color_expr(expr: &str, defs: &HashMap<String, String>, depth: u8) -> Option<[u8; 4]> {
    if depth > 16 {
        return None;
    }
    let s = expr.trim();
    if s.is_empty() {
        return None;
    }

    if let Some(alias) = s.strip_prefix('@') {
        let key = alias.trim();
        let target = defs.get(key)?;
        return parse_color_expr(target, defs, depth + 1);
    }

    if let Some(hex) = s.strip_prefix('#') {
        return parse_hex_color(hex);
    }

    if let Some(inner) = strip_call(s, "rgb") {
        return parse_rgb_fn(inner);
    }
    if let Some(inner) = strip_call(s, "rgba") {
        return parse_rgb_fn(inner);
    }
    if let Some(inner) = strip_call(s, "alpha") {
        let args = split_top_level_args(inner);
        if args.len() == 2 {
            let base = parse_color_expr(args[0], defs, depth + 1)?;
            let factor = args[1].trim().parse::<f32>().ok()?;
            let a = ((base[3] as f32) * factor).round().clamp(0.0, 255.0) as u8;
            return Some([base[0], base[1], base[2], a]);
        }
        return None;
    }
    if let Some(inner) = strip_call(s, "shade") {
        let args = split_top_level_args(inner);
        if args.len() == 2 {
            let base = parse_color_expr(args[0], defs, depth + 1)?;
            let factor = args[1].trim().parse::<f32>().ok()?;
            return Some(shade_rgb(base, factor));
        }
        return None;
    }
    if let Some(inner) = strip_call(s, "mix") {
        let args = split_top_level_args(inner);
        if args.len() == 3 {
            let c1 = parse_color_expr(args[0], defs, depth + 1)?;
            let c2 = parse_color_expr(args[1], defs, depth + 1)?;
            let t = args[2].trim().parse::<f32>().ok()?.clamp(0.0, 1.0);
            return Some(mix_rgba(c1, c2, t));
        }
        return None;
    }

    match s.to_ascii_lowercase().as_str() {
        "white" => Some([255, 255, 255, 255]),
        "black" => Some([0, 0, 0, 255]),
        "transparent" => Some([0, 0, 0, 0]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        _ => None,
    }
}

fn strip_call<'a>(s: &'a str, fn_name: &str) -> Option<&'a str> {
    let trimmed = s.trim();
    if trimmed.len() <= fn_name.len() + 2 {
        return None;
    }
    let prefix = &trimmed[..fn_name.len()];
    if !prefix.eq_ignore_ascii_case(fn_name) {
        return None;
    }
    let rest = trimmed[fn_name.len()..].trim_start();
    if rest.starts_with('(') && rest.ends_with(')') {
        Some(&rest[1..rest.len() - 1])
    } else {
        None
    }
}

fn split_top_level_args(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(inner[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_hex_color(hex: &str) -> Option<[u8; 4]> {
    let h = hex.trim();
    match h.len() {
        3 => {
            let r = parse_hex_nibble(h.as_bytes()[0])? * 17;
            let g = parse_hex_nibble(h.as_bytes()[1])? * 17;
            let b = parse_hex_nibble(h.as_bytes()[2])? * 17;
            Some([r, g, b, 255])
        }
        4 => {
            let r = parse_hex_nibble(h.as_bytes()[0])? * 17;
            let g = parse_hex_nibble(h.as_bytes()[1])? * 17;
            let b = parse_hex_nibble(h.as_bytes()[2])? * 17;
            let a = parse_hex_nibble(h.as_bytes()[3])? * 17;
            Some([r, g, b, a])
        }
        6 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            Some([r, g, b, 255])
        }
        8 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            let a = u8::from_str_radix(&h[6..8], 16).ok()?;
            Some([r, g, b, a])
        }
        _ => None,
    }
}

fn parse_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_rgb_fn(inner: &str) -> Option<[u8; 4]> {
    if !inner.contains(',') {
        // CSS Color 4 syntax: `r g b` or `r g b / a`
        let normalized = inner.replace('/', " ");
        let tokens: Vec<&str> = normalized.split_whitespace().collect();
        if tokens.len() < 3 || tokens.len() > 4 {
            return None;
        }
        let r = parse_channel(tokens[0])?;
        let g = parse_channel(tokens[1])?;
        let b = parse_channel(tokens[2])?;
        let a = if tokens.len() == 4 {
            parse_alpha(tokens[3])?
        } else {
            255
        };
        return Some([r, g, b, a]);
    }

    let parts: Vec<&str> = inner
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() == 3 {
        let r = parse_channel(parts[0])?;
        let g = parse_channel(parts[1])?;
        let b = parse_channel(parts[2])?;
        Some([r, g, b, 255])
    } else if parts.len() == 4 {
        let r = parse_channel(parts[0])?;
        let g = parse_channel(parts[1])?;
        let b = parse_channel(parts[2])?;
        let a = parse_alpha(parts[3])?;
        Some([r, g, b, a])
    } else {
        None
    }
}

fn parse_channel(tok: &str) -> Option<u8> {
    let t = tok.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let v = pct.trim().parse::<f32>().ok()?;
        Some((v * 2.55).round().clamp(0.0, 255.0) as u8)
    } else {
        let v = t.parse::<f32>().ok()?;
        Some(v.round().clamp(0.0, 255.0) as u8)
    }
}

fn parse_alpha(tok: &str) -> Option<u8> {
    let t = tok.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let v = pct.trim().parse::<f32>().ok()?;
        Some((v * 2.55).round().clamp(0.0, 255.0) as u8)
    } else {
        let v = t.parse::<f32>().ok()?;
        if v <= 1.0 {
            Some((v * 255.0).round().clamp(0.0, 255.0) as u8)
        } else {
            Some(v.round().clamp(0.0, 255.0) as u8)
        }
    }
}

#[inline]
pub fn with_alpha(color: [u8; 4], alpha: u8) -> [u8; 4] {
    [color[0], color[1], color[2], alpha]
}

#[inline]
fn opaque(color: [u8; 4]) -> [u8; 4] {
    [color[0], color[1], color[2], 255]
}

#[inline]
pub fn luminance(color: [u8; 4]) -> f32 {
    (0.2126 * color[0] as f32 + 0.7152 * color[1] as f32 + 0.0722 * color[2] as f32) / 255.0
}

#[inline]
pub fn contrast_text(bg: [u8; 4]) -> [u8; 4] {
    if luminance(bg) > 0.55 {
        [24, 24, 28, 255]
    } else {
        [245, 245, 248, 255]
    }
}

#[inline]
pub fn shade_rgb(color: [u8; 4], factor: f32) -> [u8; 4] {
    let f = factor.max(0.0);
    [
        (color[0] as f32 * f).round().clamp(0.0, 255.0) as u8,
        (color[1] as f32 * f).round().clamp(0.0, 255.0) as u8,
        (color[2] as f32 * f).round().clamp(0.0, 255.0) as u8,
        color[3],
    ]
}

#[inline]
pub fn mix_rgb(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    [
        (a[0] as f32 * inv + b[0] as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a[1] as f32 * inv + b[1] as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a[2] as f32 * inv + b[2] as f32 * t).round().clamp(0.0, 255.0) as u8,
        255,
    ]
}

#[inline]
fn mix_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    [
        (a[0] as f32 * inv + b[0] as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a[1] as f32 * inv + b[1] as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a[2] as f32 * inv + b[2] as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a[3] as f32 * inv + b[3] as f32 * t).round().clamp(0.0, 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_rgb_rgba_formats() {
        assert_eq!(parse_color_value("#abc"), Some([0xaa, 0xbb, 0xcc, 255]));
        assert_eq!(parse_color_value("#abcd"), Some([0xaa, 0xbb, 0xcc, 0xdd]));
        assert_eq!(parse_color_value("#3584e4"), Some([0x35, 0x84, 0xe4, 255]));
        assert_eq!(parse_color_value("#3584e480"), Some([0x35, 0x84, 0xe4, 0x80]));
        assert_eq!(parse_color_value("rgb(10, 20, 30)"), Some([10, 20, 30, 255]));
        assert_eq!(parse_color_value("rgba(10, 20, 30, 0.5)"), Some([10, 20, 30, 128]));
        assert_eq!(parse_color_value("rgb(50% 0% 100% / 50%)"), Some([128, 0, 255, 128]));
    }

    #[test]
    fn resolves_aliases_and_functions_with_cycle_guard() {
        let css = r#"
            /* Header comment */
            @define-color base_accent #3584e4;
            @define-color theme_selected_bg_color @base_accent;
            @define-color accent_bg_color @theme_selected_bg_color;
            @define-color translucent_accent alpha(@accent_bg_color, 0.5);
            @define-color cycle_a @cycle_b;
            @define-color cycle_b @cycle_a;
        "#;
        let defs = parse_gtk_css_colors(css);
        assert_eq!(resolve_color("accent_bg_color", &defs), Some([0x35, 0x84, 0xe4, 255]));
        assert_eq!(
            resolve_color("translucent_accent", &defs),
            Some([0x35, 0x84, 0xe4, 128])
        );
        assert_eq!(resolve_color("cycle_a", &defs), None);
    }

    #[test]
    fn applies_layer_priority_and_detects_light_vs_dark() {
        let system_css = "@define-color theme_bg_color #f6f5f4; @define-color accent_bg_color #112233;";
        let user_css = "@define-color accent_bg_color #33cc55;";
        let light = Theme::from_gtk_css(&[system_css, user_css], None);
        assert!(!light.is_dark());
        assert_eq!(light.window_bg, [0xf6, 0xf5, 0xf4, 255]);
        assert_eq!(light.accent, [0x33, 0xcc, 0x55, 255]);

        let dark = Theme::from_gtk_css(&["@define-color theme_bg_color #242424;"], Some(true));
        assert!(dark.is_dark());
        assert_eq!(dark.window_bg, [0x24, 0x24, 0x24, 255]);
        assert_eq!(dark.canvas_bg, [0x24, 0x24, 0x24, 128]);
    }

    #[test]
    fn canvas_bg_defaults_to_50_percent_and_supports_custom_alpha() {
        let css = "@define-color window_bg_color #181616; @define-color accent_color #c4b28a;";
        let mut theme = Theme::from_gtk_css(&[css], Some(true));
        assert_eq!(theme.window_bg, [0x18, 0x16, 0x16, 255]);
        assert_eq!(theme.canvas_bg, [0x18, 0x16, 0x16, 128]);
        assert_eq!(theme.accent, [0xc4, 0xb2, 0x8a, 255]);

        theme.set_canvas_alpha(0.75);
        assert_eq!(theme.canvas_bg, [0x18, 0x16, 0x16, 191]);
        theme.set_canvas_alpha(1.0);
        assert_eq!(theme.canvas_bg, [0x18, 0x16, 0x16, 255]);
    }

    #[test]
    fn parses_settings_ini_dark_flag() {
        let ini = "[Settings]\n# comment\ngtk-application-prefer-dark-theme=1\n";
        assert_eq!(parse_settings_prefer_dark(ini), Some(true));
        let ini_false = "[Settings]\ngtk-application-prefer-dark-theme = false\n";
        assert_eq!(parse_settings_prefer_dark(ini_false), Some(false));
        assert_eq!(parse_settings_prefer_dark("[Settings]\n"), None);
    }

    #[test]
    fn load_system_does_not_panic() {
        let theme = Theme::load_system();
        assert_eq!(theme.window_bg[3], 255);
        assert_eq!(theme.fg[3], 255);
    }
}
