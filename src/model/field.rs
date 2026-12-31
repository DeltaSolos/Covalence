use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::geometry::Rect;
use crate::model::stroke::Stroke;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    SingleLineText,
    MultiLineText,
    TableCell,
    Checkbox,
    DrawingMathBox,
}

impl FieldType {
    pub fn short_tag(self) -> &'static str {
        match self {
            FieldType::SingleLineText => "line",
            FieldType::MultiLineText => "area",
            FieldType::TableCell => "cell",
            FieldType::Checkbox => "chk",
            FieldType::DrawingMathBox => "draw",
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            FieldType::SingleLineText => FieldType::MultiLineText,
            FieldType::MultiLineText => FieldType::TableCell,
            FieldType::TableCell => FieldType::Checkbox,
            FieldType::Checkbox => FieldType::DrawingMathBox,
            FieldType::DrawingMathBox => FieldType::SingleLineText,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::SingleLineText),
            1 => Some(Self::MultiLineText),
            2 => Some(Self::TableCell),
            3 => Some(Self::Checkbox),
            4 => Some(Self::DrawingMathBox),
            _ => None,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::SingleLineText => 0,
            Self::MultiLineText => 1,
            Self::TableCell => 2,
            Self::Checkbox => 3,
            Self::DrawingMathBox => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldSource {
    DetectedDigital,
    DetectedOcr,
    Manual,
}

impl FieldSource {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::DetectedDigital => 0,
            Self::DetectedOcr => 1,
            Self::Manual => 2,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::DetectedDigital),
            1 => Some(Self::DetectedOcr),
            2 => Some(Self::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontFamilyHint {
    Sans,
    Serif,
    Monospace,
}

#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if hb.len() < n {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let last_start = hb.len() - n;
    let mut i = 0;
    while i <= last_start {
        let b = hb[i];
        if b == first || b == first_upper {
            let mut j = 1;
            while j < n && hb[i + j].to_ascii_lowercase() == needle_lower[j] {
                j += 1;
            }
            if j == n {
                return true;
            }
        }
        i += 1;
    }
    false
}

impl FontFamilyHint {
    #[inline]
    pub fn from_pdf_font_name(name: &str) -> Self {
        if contains_ascii_ignore_case(name, b"mono")
            || contains_ascii_ignore_case(name, b"courier")
            || contains_ascii_ignore_case(name, b"consolas")
            || contains_ascii_ignore_case(name, b"code")
        {
            Self::Monospace
        } else if contains_ascii_ignore_case(name, b"times")
            || contains_ascii_ignore_case(name, b"serif")
            || contains_ascii_ignore_case(name, b"garamond")
            || contains_ascii_ignore_case(name, b"georgia")
            || contains_ascii_ignore_case(name, b"cmr")
            || contains_ascii_ignore_case(name, b"pagella")
        {
            Self::Serif
        } else {
            Self::Sans
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Sans => 0,
            Self::Serif => 1,
            Self::Monospace => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Serif,
            2 => Self::Monospace,
            _ => Self::Sans,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FontHint {
    pub family: FontFamilyHint,
    pub size_pt: f32,
    pub pdf_font_name: Option<String>,
    /// Optional native installed system font family name (e.g. `"Inter"`, `"Noto Serif"`, `"JetBrains Mono"`).
    #[serde(default)]
    pub custom_family: Option<String>,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub strikethrough: bool,
    #[serde(default)]
    pub color: Option<[u8; 4]>,
}

impl FontHint {
    pub fn new(family: FontFamilyHint, size_pt: f32, pdf_font_name: Option<String>) -> Self {
        Self {
            family,
            size_pt,
            pdf_font_name,
            custom_family: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            color: None,
        }
    }

    pub fn has_rich_style(&self) -> bool {
        self.custom_family
            .as_deref()
            .is_some_and(|s| !s.is_empty() && !matches!(s, "Sans" | "Serif" | "Monospace"))
            || self.bold
            || self.italic
            || self.underline
            || self.strikethrough
            || self.color.is_some()
    }

    pub fn display_family_name(&self) -> &str {
        if let Some(cf) = self.custom_family.as_deref().filter(|s| !s.is_empty()) {
            return cf;
        }
        match self.family {
            FontFamilyHint::Sans => "Sans",
            FontFamilyHint::Serif => "Serif",
            FontFamilyHint::Monospace => "Monospace",
        }
    }
}

/// Per-character-range rich text formatting span inside a `FillableField`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TextStyleSpan {
    pub start_char: usize,
    pub end_char: usize,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub size_pt: Option<f32>,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub underline: Option<bool>,
    #[serde(default)]
    pub strikethrough: Option<bool>,
    #[serde(default)]
    pub color: Option<[u8; 4]>,
}

impl TextStyleSpan {
    pub fn is_empty_style(&self) -> bool {
        self.font_family.is_none()
            && self.size_pt.is_none()
            && self.bold.is_none()
            && self.italic.is_none()
            && self.underline.is_none()
            && self.strikethrough.is_none()
            && self.color.is_none()
    }
}

/// Patch applied to either an entire field or a selected character range `(lo, hi)`.
#[derive(Debug, Clone, Default)]
pub struct TextStylePatch {
    pub font_family: Option<String>,
    pub size_pt: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strikethrough: Option<bool>,
    pub color: Option<[u8; 4]>,
}

/// Fully resolved formatting attributes for a single character / run.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCharStyle {
    pub family: FontFamilyHint,
    pub custom_family: Option<String>,
    pub size_pt: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub color: [u8; 4],
}

/// Zero-allocation borrowed view of resolved character formatting attributes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedCharStyleRef<'a> {
    pub family: FontFamilyHint,
    pub custom_family: Option<&'a str>,
    pub size_pt: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub color: [u8; 4],
}

impl<'a> ResolvedCharStyleRef<'a> {
    #[inline]
    pub fn to_owned_style(self) -> ResolvedCharStyle {
        ResolvedCharStyle {
            family: self.family,
            custom_family: self.custom_family.map(str::to_owned),
            size_pt: self.size_pt,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
            color: self.color,
        }
    }
}

/// Deterministic stable ID computed from `(page_index, quantized_bbox, field_type)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FieldId(pub String);

impl FieldId {
    /// Generates a deterministic ID by quantizing bounding box coordinates to 4pt buckets
    /// so minor DPI/re-scan jitter preserves stable field IDs.
    pub fn deterministic(page_index: usize, rect: Rect, field_type: FieldType) -> Self {
        let qx = (rect.x / 4.0).round() as i32;
        let qy = (rect.y / 4.0).round() as i32;
        let qw = (rect.w / 4.0).round() as i32;
        let qh = (rect.h / 4.0).round() as i32;

        let mut hasher = Sha256::new();
        hasher.update((page_index as u32).to_le_bytes());
        hasher.update(qx.to_le_bytes());
        hasher.update(qy.to_le_bytes());
        hasher.update(qw.to_le_bytes());
        hasher.update(qh.to_le_bytes());
        hasher.update([field_type.to_u8()]);
        let digest = hasher.finalize();

        let hex = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        Self(format!("p{}_{}_{}", page_index + 1, field_type.short_tag(), hex))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for FieldId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Configuration for an embedded 2D vector mathematical plot attached directly to a
/// `FillableField` so the LaTeX equation header and 2D coordinate plot act as ONE unified
/// movable, resizable, live-editable, and undoable object (preserving `handwritten_source`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MathPlotSpec {
    pub x_min: f64,
    pub x_max: f64,
    #[serde(default)]
    pub y_min: Option<f64>,
    #[serde(default)]
    pub y_max: Option<f64>,
    #[serde(default = "default_plot_show_grid")]
    pub show_grid: bool,
}

fn default_plot_show_grid() -> bool {
    true
}

impl Default for MathPlotSpec {
    fn default() -> Self {
        Self {
            x_min: -6.0,
            x_max: 6.0,
            y_min: None,
            y_max: None,
            show_grid: true,
        }
    }
}

impl MathPlotSpec {
    pub fn with_x_range(x_min: f64, x_max: f64) -> Self {
        let (lo, hi) = if x_min.is_finite() && x_max.is_finite() && x_max > x_min {
            (x_min, x_max)
        } else {
            (-6.0, 6.0)
        };
        Self {
            x_min: lo,
            x_max: hi,
            y_min: None,
            y_max: None,
            show_grid: true,
        }
    }

    /// Zooms the plot x-domain (and explicit y-domain if set) around its center by `factor`
    /// (`factor < 1.0` zooms in, `factor > 1.0` zooms out).
    pub fn zoom_by(&mut self, factor: f64) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let cx = 0.5 * (self.x_min + self.x_max);
        let half_x = (0.5 * (self.x_max - self.x_min) * factor).clamp(0.25, 1000.0);
        self.x_min = cx - half_x;
        self.x_max = cx + half_x;
        if let (Some(ymin), Some(ymax)) = (self.y_min, self.y_max) {
            let cy = 0.5 * (ymin + ymax);
            let half_y = (0.5 * (ymax - ymin) * factor).clamp(0.25, 1000.0);
            self.y_min = Some(cy - half_y);
            self.y_max = Some(cy + half_y);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillableField {
    pub id: FieldId,
    pub page_index: usize,
    pub rect: Rect,
    pub field_type: FieldType,
    pub value: String,
    pub checked: bool,
    pub label: Option<String>,
    pub prompt: Option<String>,
    pub font_hint: Option<FontHint>,
    pub source: FieldSource,
    /// Preserved across manual re-scans.
    pub user_modified: bool,
    /// Soft-deleted / ignored by user so re-scan won't resurrect it.
    pub deleted: bool,
    /// When true (or when `value` contains `$...$` / LaTeX commands), renders equation typography.
    #[serde(default)]
    pub is_math: bool,
    /// Original handwritten strokes preserved after Ink-to-Text / Ink-to-Math / Ink-to-Plot
    /// conversion (displayed on hover/select in-editor; NEVER baked into exported shareable PDFs).
    #[serde(default)]
    pub handwritten_source: Option<Vec<Stroke>>,
    /// Per-range rich text formatting spans (bold, italic, underline, strikethrough, font family, size, color).
    #[serde(default)]
    pub style_spans: Vec<TextStyleSpan>,
    /// Optional embedded 2D coordinate plot rendered beneath the LaTeX equation header as ONE
    /// unified object.
    #[serde(default)]
    pub plot: Option<MathPlotSpec>,
    /// Multi-layer annotation owner (`0` = default `"Main"` layer).
    #[serde(default)]
    pub layer_id: u32,
}

impl FillableField {
    pub fn new(
        page_index: usize,
        rect: Rect,
        field_type: FieldType,
        source: FieldSource,
    ) -> Self {
        Self {
            id: FieldId::deterministic(page_index, rect, field_type),
            page_index,
            rect,
            field_type,
            value: String::new(),
            checked: false,
            label: None,
            prompt: None,
            font_hint: None,
            source,
            user_modified: source == FieldSource::Manual,
            deleted: false,
            is_math: false,
            handwritten_source: None,
            style_spans: Vec::new(),
            plot: None,
            layer_id: 0,
        }
    }

    pub fn has_rich_formatting(&self) -> bool {
        !self.style_spans.is_empty()
            || self.font_hint.as_ref().is_some_and(FontHint::has_rich_style)
    }

    /// Returns `true` when this field should render math expressions in the bundled handwritten
    /// font (`Excalifont` + handwritten-style math layout) instead of formal LaTeX serif.
    pub fn is_handwritten_math_style(&self) -> bool {
        self.font_hint
            .as_ref()
            .and_then(|h| h.custom_family.as_deref())
            .is_some_and(|fam| {
                fam.eq_ignore_ascii_case("Excalifont") || fam.eq_ignore_ascii_case("Handwritten")
            })
    }

    /// Zero-allocation borrowed resolution of effective character formatting at `char_idx`,
    /// layering `style_spans` over `font_hint`.
    #[inline]
    pub fn style_at_char_ref(
        &self,
        char_idx: usize,
        default_family: FontFamilyHint,
        default_size_pt: f32,
        default_color: [u8; 4],
    ) -> ResolvedCharStyleRef<'_> {
        let fh = self.font_hint.as_ref();
        let mut family = fh.map(|h| h.family).unwrap_or(default_family);
        let mut custom_family = fh.and_then(|h| h.custom_family.as_deref());
        let mut size_pt = fh.map(|h| h.size_pt).unwrap_or(default_size_pt);
        let mut bold = fh.is_some_and(|h| h.bold);
        let mut italic = fh.is_some_and(|h| h.italic);
        let mut underline = fh.is_some_and(|h| h.underline);
        let mut strikethrough = fh.is_some_and(|h| h.strikethrough);
        let mut color = fh.and_then(|h| h.color).unwrap_or(default_color);

        if !self.style_spans.is_empty() {
            let mut span_family_override: Option<&str> = None;
            for span in &self.style_spans {
                if char_idx >= span.start_char && char_idx < span.end_char {
                    if let Some(fam) = span.font_family.as_deref() {
                        span_family_override = Some(fam);
                    }
                    if let Some(sz) = span.size_pt {
                        size_pt = sz.clamp(5.0, 72.0);
                    }
                    if let Some(b) = span.bold {
                        bold = b;
                    }
                    if let Some(it) = span.italic {
                        italic = it;
                    }
                    if let Some(u) = span.underline {
                        underline = u;
                    }
                    if let Some(st) = span.strikethrough {
                        strikethrough = st;
                    }
                    if let Some(c) = span.color {
                        color = c;
                    }
                }
            }
            if let Some(fam) = span_family_override {
                match fam {
                    "Sans" => {
                        family = FontFamilyHint::Sans;
                        custom_family = None;
                    }
                    "Serif" => {
                        family = FontFamilyHint::Serif;
                        custom_family = None;
                    }
                    "Monospace" => {
                        family = FontFamilyHint::Monospace;
                        custom_family = None;
                    }
                    other => {
                        family = FontFamilyHint::from_pdf_font_name(other);
                        custom_family = Some(other);
                    }
                }
            }
        }

        ResolvedCharStyleRef {
            family,
            custom_family,
            size_pt,
            bold,
            italic,
            underline,
            strikethrough,
            color,
        }
    }

    /// Resolves effective character formatting at `char_idx`, layering `style_spans` over `font_hint`.
    #[inline]
    pub fn style_at_char(
        &self,
        char_idx: usize,
        default_family: FontFamilyHint,
        default_size_pt: f32,
        default_color: [u8; 4],
    ) -> ResolvedCharStyle {
        self.style_at_char_ref(char_idx, default_family, default_size_pt, default_color)
            .to_owned_style()
    }

    /// Applies `patch` to the character range `[lo, hi)` cleanly, splitting any overlapping spans.
    pub fn apply_style_to_range(&mut self, lo: usize, hi: usize, patch: &TextStylePatch) {
        let n = self.value.chars().count();
        let lo = lo.min(n);
        let hi = hi.min(n);
        if hi <= lo {
            return;
        }
        // Build sorted split boundaries across existing spans + [lo, hi)
        let mut pts = vec![0usize, lo, hi, n];
        for sp in &self.style_spans {
            let s = sp.start_char.min(n);
            let e = sp.end_char.min(n);
            if e > s {
                pts.push(s);
                pts.push(e);
            }
        }
        pts.sort_unstable();
        pts.dedup();

        let mut merged: Vec<TextStyleSpan> = Vec::new();
        for win in pts.windows(2) {
            let a = win[0];
            let b = win[1];
            if b <= a {
                continue;
            }
            let mut acc = TextStyleSpan {
                start_char: a,
                end_char: b,
                ..TextStyleSpan::default()
            };
            for sp in &self.style_spans {
                if a >= sp.start_char && b <= sp.end_char {
                    if sp.font_family.is_some() {
                        acc.font_family = sp.font_family.clone();
                    }
                    if sp.size_pt.is_some() {
                        acc.size_pt = sp.size_pt;
                    }
                    if sp.bold.is_some() {
                        acc.bold = sp.bold;
                    }
                    if sp.italic.is_some() {
                        acc.italic = sp.italic;
                    }
                    if sp.underline.is_some() {
                        acc.underline = sp.underline;
                    }
                    if sp.strikethrough.is_some() {
                        acc.strikethrough = sp.strikethrough;
                    }
                    if sp.color.is_some() {
                        acc.color = sp.color;
                    }
                }
            }
            if a >= lo && b <= hi {
                if let Some(fam) = &patch.font_family {
                    acc.font_family = Some(fam.clone());
                }
                if let Some(sz) = patch.size_pt {
                    acc.size_pt = Some(sz.clamp(5.0, 72.0));
                }
                if let Some(v) = patch.bold {
                    acc.bold = Some(v);
                }
                if let Some(v) = patch.italic {
                    acc.italic = Some(v);
                }
                if let Some(v) = patch.underline {
                    acc.underline = Some(v);
                }
                if let Some(v) = patch.strikethrough {
                    acc.strikethrough = Some(v);
                }
                if let Some(c) = patch.color {
                    acc.color = Some(c);
                }
            }
            if acc.is_empty_style() {
                continue;
            }
            if let Some(last) = merged.last_mut() {
                if last.end_char == acc.start_char
                    && last.font_family == acc.font_family
                    && last.size_pt == acc.size_pt
                    && last.bold == acc.bold
                    && last.italic == acc.italic
                    && last.underline == acc.underline
                    && last.strikethrough == acc.strikethrough
                    && last.color == acc.color
                {
                    last.end_char = acc.end_char;
                    continue;
                }
            }
            merged.push(acc);
        }
        self.style_spans = merged;
    }

    /// Applies `patch` to the whole field's base `font_hint` (and clears conflicting span overrides
    /// for the patched attributes so changing the whole box updates uniformly).
    pub fn apply_style_to_field(&mut self, patch: &TextStylePatch, fallback_size_pt: f32) {
        let fh = self.font_hint.get_or_insert_with(|| {
            FontHint::new(FontFamilyHint::Sans, fallback_size_pt.clamp(6.0, 72.0), None)
        });
        if let Some(fam) = &patch.font_family {
            match fam.as_str() {
                "Sans" => {
                    fh.family = FontFamilyHint::Sans;
                    fh.custom_family = None;
                }
                "Serif" => {
                    fh.family = FontFamilyHint::Serif;
                    fh.custom_family = None;
                }
                "Monospace" => {
                    fh.family = FontFamilyHint::Monospace;
                    fh.custom_family = None;
                }
                other => {
                    fh.family = FontFamilyHint::from_pdf_font_name(other);
                    fh.custom_family = Some(other.to_string());
                }
            }
            for sp in &mut self.style_spans {
                sp.font_family = None;
            }
        }
        if let Some(sz) = patch.size_pt {
            fh.size_pt = sz.clamp(5.0, 72.0);
            for sp in &mut self.style_spans {
                sp.size_pt = None;
            }
        }
        if let Some(v) = patch.bold {
            fh.bold = v;
            for sp in &mut self.style_spans {
                sp.bold = None;
            }
        }
        if let Some(v) = patch.italic {
            fh.italic = v;
            for sp in &mut self.style_spans {
                sp.italic = None;
            }
        }
        if let Some(v) = patch.underline {
            fh.underline = v;
            for sp in &mut self.style_spans {
                sp.underline = None;
            }
        }
        if let Some(v) = patch.strikethrough {
            fh.strikethrough = v;
            for sp in &mut self.style_spans {
                sp.strikethrough = None;
            }
        }
        if let Some(c) = patch.color {
            fh.color = Some(c);
            for sp in &mut self.style_spans {
                sp.color = None;
            }
        }
        self.style_spans.retain(|sp| !sp.is_empty_style());
    }

    /// Returns true if this field should render LaTeX math equations when not being actively edited.
    #[inline]
    pub fn has_math_content(&self) -> bool {
        if self.is_math || self.plot.is_some() {
            return true;
        }
        let v = self.value.trim();
        if v.is_empty() {
            return false;
        }
        let mut dollars = 0u32;
        let mut has_backslash = false;
        for &b in v.as_bytes() {
            if b == b'$' {
                dollars += 1;
                if dollars >= 2 {
                    return true;
                }
            } else if b == b'\\' {
                has_backslash = true;
            }
        }
        if !has_backslash {
            return false;
        }
        v.contains("\\frac")
            || v.contains("\\sqrt")
            || v.contains("\\sum")
            || v.contains("\\int")
            || v.contains("\\alpha")
            || v.contains("\\beta")
            || v.contains("\\pi")
            || v.contains("\\begin{")
            || v.contains("\\det")
            || v.contains("\\Omega")
            || v.contains("\\mu")
            || v.contains("\\sin")
            || v.contains("\\cos")
            || v.contains("\\tan")
            || v.contains("\\ln")
            || v.contains("\\log")
            || v.contains("\\implies")
            || v.contains("\\text{")
            || v.contains("\\mathrm{")
    }

    pub fn is_empty(&self) -> bool {
        match self.field_type {
            FieldType::Checkbox => !self.checked,
            _ => self.value.trim().is_empty(),
        }
    }

    /// Split a field horizontally into two fields at `split_ratio` (e.g. 0.5).
    pub fn split_horizontal(&self, split_ratio: f32) -> (FillableField, FillableField) {
        let ratio = split_ratio.clamp(0.15, 0.85);
        let gap = 4.0_f32.min(self.rect.w * 0.1);
        let left_w = (self.rect.w * ratio - gap * 0.5).max(8.0);
        let right_x = self.rect.x + left_w + gap;
        let right_w = (self.rect.right() - right_x).max(8.0);

        let mut left = FillableField::new(
            self.page_index,
            Rect::new(self.rect.x, self.rect.y, left_w, self.rect.h),
            self.field_type,
            FieldSource::Manual,
        );
        left.label = self.label.clone();
        left.prompt = self.prompt.clone();
        left.font_hint = self.font_hint.clone();
        left.value = self.value.clone();

        let mut right = FillableField::new(
            self.page_index,
            Rect::new(right_x, self.rect.y, right_w, self.rect.h),
            self.field_type,
            FieldSource::Manual,
        );
        right.prompt = self.prompt.clone();
        right.font_hint = self.font_hint.clone();

        (left, right)
    }

    /// Merge two fields into a single field spanning their union bounding box.
    pub fn merge_with(&self, other: &FillableField) -> FillableField {
        let rect = self.rect.union(&other.rect);
        let field_type = if rect.h > 32.0 && self.field_type == FieldType::SingleLineText {
            FieldType::MultiLineText
        } else {
            self.field_type
        };
        let mut merged = FillableField::new(self.page_index, rect, field_type, FieldSource::Manual);
        merged.label = self.label.clone().or_else(|| other.label.clone());
        merged.prompt = self.prompt.clone().or_else(|| other.prompt.clone());
        merged.font_hint = self.font_hint.clone().or_else(|| other.font_hint.clone());
        merged.value = match (self.value.trim().is_empty(), other.value.trim().is_empty()) {
            (false, false) => format!("{} {}", self.value.trim(), other.value.trim()),
            (false, true) => self.value.clone(),
            (true, false) => other.value.clone(),
            (true, true) => String::new(),
        };
        merged
    }
}

/// Returns `(move_tab, delete_btn, resize_tl, resize_br)` in PDF page coordinates for a focused
/// non-Checkbox text field so pointer hit-testing and tiny-skia rendering match 1:1.
/// - `move_tab`: centered at the top middle of the text box
/// - `delete_btn`: top-right `x` button
/// - `resize_tl`: top-left corner resize handle
/// - `resize_br`: bottom-right corner resize handle
pub fn field_control_rects_full(field_rect: Rect, zoom: f32) -> (Rect, Rect, Rect, Rect) {
    let inv_z = 1.0 / zoom.max(0.35);
    let move_w = 24.0 * inv_z;
    let move_h = 12.0 * inv_z;
    let del_s = 13.0 * inv_z;
    let rsz = 9.0 * inv_z;

    let move_tab = Rect::new(
        field_rect.x + (field_rect.w - move_w) * 0.5,
        field_rect.y - move_h,
        move_w,
        move_h,
    );
    let delete_btn = Rect::new(
        field_rect.right() - del_s,
        field_rect.y - del_s,
        del_s,
        del_s,
    );
    let resize_tl = Rect::new(
        field_rect.x - rsz * 0.5,
        field_rect.y - rsz * 0.5,
        rsz,
        rsz,
    );
    let resize_br = Rect::new(
        field_rect.right() - rsz * 0.5,
        field_rect.bottom() - rsz * 0.5,
        rsz,
        rsz,
    );
    (move_tab, delete_btn, resize_tl, resize_br)
}

/// Returns `(move_tab, delete_btn, resize_br)` in PDF page coordinates for a focused
/// non-Checkbox text field.
pub fn field_control_rects(field_rect: Rect, zoom: f32) -> (Rect, Rect, Rect) {
    let (move_tab, delete_btn, _resize_tl, resize_br) = field_control_rects_full(field_rect, zoom);
    (move_tab, delete_btn, resize_br)
}

/// Strictly transitive reading-order comparator: quantizes `y` into `ROW_BAND_PT` row buckets
/// so items on the same horizontal row sort left-to-right, and rows sort top-to-bottom.
pub fn cmp_reading_order(a: &FillableField, b: &FillableField) -> std::cmp::Ordering {
    const ROW_BAND_PT: f32 = 10.0;
    let row_a = (a.rect.y / ROW_BAND_PT).round() as i32;
    let row_b = (b.rect.y / ROW_BAND_PT).round() as i32;
    row_a
        .cmp(&row_b)
        .then_with(|| a.rect.x.total_cmp(&b.rect.x))
        .then_with(|| a.rect.y.total_cmp(&b.rect.y))
}
